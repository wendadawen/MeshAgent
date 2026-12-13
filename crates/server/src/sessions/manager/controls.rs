//! 会话控制原语：普通停止、停止全部与协作自动继续暂停/恢复。

use std::sync::Arc;

use mesh_protocol::{Event, Session};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::{LiveSession, is_busy, provider_err, queue_snapshot};
use crate::sessions::manager::SessionManager;
use crate::sessions::turn::begin_chat_turn;

/// `interrupt_session_all` 第一阶段（父锁内确认并确立暂停）的阶段结果。
pub(super) struct PreparedInterruptAll {
    first_err: Option<SessionError>,
    busy_children: Vec<Arc<LiveSession>>,
}

impl SessionManager {
    /// 立即发送指定排队消息：空闲态直接拉起发送；忙态先打断当前轮次，收尾后立刻启动该消息（不放行其余搁置排队）。
    pub async fn promote_queued_message(
        &self,
        session_id: &str,
        queue_id: &str,
    ) -> Result<(bool, Option<String>), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let (busy, is_top_level) = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if !state.queue.iter().any(|item| item.id == queue_id) {
                return Err(SessionError::NotFound(queue_id.to_owned()));
            }
            (
                is_busy(state.session.status),
                state.session.parent_id.is_none(),
            )
        };
        if busy {
            promote_busy_locked(&self.engine, &live, queue_id).await?;
            return Ok((false, None));
        }
        // 空闲态先拉起驱动，成功后再出队发送，确保拉起失败时不丢排队消息。
        live.ensure_driver(&self.engine).await?;
        let (removed, sid, queue) = {
            let mut state = live.inner.lock().await;
            let Some(pos) = state.queue.iter().position(|item| item.id == queue_id) else {
                return Err(SessionError::NotFound(queue_id.to_owned()));
            };
            let Some(item) = state.queue.remove(pos) else {
                return Err(SessionError::NotFound(queue_id.to_owned()));
            };
            state.hold_queue = false;
            (item, state.session.id.clone(), queue_snapshot(&state.queue))
        };
        engine::publish(&self.engine, Some(&sid), Event::QueueUpdated { queue }).await?;
        begin_chat_turn(
            &self.engine,
            &live,
            &removed.text,
            removed.images,
            is_top_level,
        )
        .await?;
        Ok((false, None))
    }

    /// 仅打断当前会话的当前执行；顶层会话同步持久化暂停协作自动继续，直到用户主动继续。
    pub async fn interrupt_session(&self, session_id: &str) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let is_top_level = live.inner.lock().await.session.parent_id.is_none();
        interrupt_live_locked(&self.engine, &live, None, is_top_level).await
    }

    /// 受限入口：在子会话 `action` 锁内复核 `parent_id` 归属后打断其当前执行（不暂停任何顶层自动继续，不持双锁）。
    pub async fn interrupt_owned_child(
        &self,
        parent_id: &str,
        child_id: &str,
    ) -> Result<(), SessionError> {
        let Some(live) = self.existing_owned_child_live(parent_id, child_id).await? else {
            return Err(SessionError::Idle);
        };
        live.touch().await;
        let _action = live.action.lock().await;
        Self::check_owned_child(&live.inner.lock().await.session, parent_id)?;
        self.ensure_active_top_parent(parent_id).await?;
        interrupt_live_locked(&self.engine, &live, Some(parent_id), false).await
    }

    /// 核对子会话归属与归档状态（在子锁内或未驻留快照上复用）。
    pub(in crate::sessions) fn check_owned_child(
        session: &Session,
        parent_id: &str,
    ) -> Result<(), SessionError> {
        if session.parent_id.as_deref() != Some(parent_id) {
            return Err(SessionError::InvalidInput(format!(
                "子会话 {} 不属于当前父会话，无权操作",
                session.id
            )));
        }
        if session.archived {
            return Err(SessionError::Archived);
        }
        Ok(())
    }

    /// 仅读取已驻留内存的子会话；未驻留时按库内快照核对归属与父态，避免无效请求污染 `lives`。
    pub(in crate::sessions) async fn existing_owned_child_live(
        &self,
        parent_id: &str,
        child_id: &str,
    ) -> Result<Option<Arc<LiveSession>>, SessionError> {
        if let Some(live) = self.lives.lock().await.get(child_id).cloned() {
            return Ok(Some(live));
        }
        let stored = self.load_session(child_id).await?;
        Self::check_owned_child(&stored, parent_id)?;
        self.ensure_active_top_parent(parent_id).await?;
        Ok(self.lives.lock().await.get(child_id).cloned())
    }

    /// 复核父会话未归档且为顶层会话（仅读快照，不持有父 `action` 锁）。
    pub(in crate::sessions) async fn ensure_active_top_parent(
        &self,
        parent_id: &str,
    ) -> Result<(), SessionError> {
        let parent = self.get_session(parent_id).await?;
        if parent.archived {
            return Err(SessionError::Archived);
        }
        if parent.parent_id.is_some() {
            return Err(SessionError::InvalidInput(
                "仅顶层主会话允许操作下属子会话".into(),
            ));
        }
        Ok(())
    }

    /// 停止全部：先在父 `action` 锁内按真实状态确认父或未归档直属子会话存在运行中工作，
    /// 再确立暂停并打断父会话；释放父锁后逐一打断已确认及新出现的忙碌直属子会话。
    /// 若已确认忙碌的子项在打断前自然完成，仍保留暂停直到用户主动继续且结果可查；
    /// 释放父锁后不再写回暂停标记，绝不覆盖并发的用户恢复或后续停止。
    pub async fn interrupt_session_all(&self, session_id: &str) -> Result<(), SessionError> {
        let prepared = self.prepare_interrupt_all(session_id).await?;
        self.finish_interrupt_all(session_id, prepared).await
    }

    /// 停止全部阶段一：在父 `action` 锁内确认运行中工作、确立暂停并打断父会话（如有）。
    pub(super) async fn prepare_interrupt_all(
        &self,
        session_id: &str,
    ) -> Result<PreparedInterruptAll, SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let (archived, is_top_level, busy) = {
            let state = live.inner.lock().await;
            (
                state.session.archived,
                state.session.parent_id.is_none(),
                is_busy(state.session.status),
            )
        };
        if archived {
            return Err(SessionError::Archived);
        }
        if !is_top_level {
            // 单层子会话无下属，按单会话打断处理。
            interrupt_live_locked(&self.engine, &live, None, false).await?;
            return Ok(PreparedInterruptAll {
                first_err: None,
                busy_children: Vec::new(),
            });
        }
        let mut busy_children = self.live_busy_attached_children(session_id).await;
        if !busy && busy_children.is_empty() {
            return Err(SessionError::Idle);
        }
        let was_paused = self
            .engine
            .store
            .is_auto_continue_paused(session_id)
            .await
            .map_err(engine::map_store)?;
        if !was_paused {
            self.engine
                .store
                .set_auto_continue_paused(session_id, true)
                .await
                .map_err(engine::map_store)?;
        }
        let mut first_err = None;
        if busy {
            // 暂停已由上方在父锁内确立；此处仅打断父执行，并在释放父锁前合并打断期间新出现的忙碌子项。
            let res = interrupt_live_locked(&self.engine, &live, None, false).await;
            for child in self.live_busy_attached_children(session_id).await {
                if !busy_children
                    .iter()
                    .any(|existing| Arc::ptr_eq(existing, &child))
                {
                    busy_children.push(child);
                }
            }
            if let Err(err) = res {
                if busy_children.is_empty() {
                    if !was_paused {
                        let _ = self
                            .engine
                            .store
                            .set_auto_continue_paused(session_id, false)
                            .await;
                    }
                    return Err(err);
                }
                if !matches!(err, SessionError::Idle) {
                    first_err = Some(err);
                }
            }
        }
        Ok(PreparedInterruptAll {
            first_err,
            busy_children,
        })
    }

    /// 停止全部阶段二：释放父锁后逐一打断已确认忙碌的直属子会话；不再改写父暂停标记。
    pub(super) async fn finish_interrupt_all(
        &self,
        session_id: &str,
        prepared: PreparedInterruptAll,
    ) -> Result<(), SessionError> {
        let mut first_err = prepared.first_err;
        for child_live in prepared.busy_children {
            child_live.touch().await;
            let _child_action = child_live.action.lock().await;
            match interrupt_live_locked(&self.engine, &child_live, Some(session_id), false).await {
                Ok(())
                | Err(
                    SessionError::Idle | SessionError::Archived | SessionError::InvalidInput(_),
                ) => {}
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// 用户主动发消息或提升排队消息后，解除顶层会话的协作自动继续暂停标记（调用方持有 `live.action`）。
    pub(super) async fn clear_auto_continue_paused(
        &self,
        session_id: &str,
        is_top_level: bool,
    ) -> Result<(), SessionError> {
        if !is_top_level {
            return Ok(());
        }
        self.engine
            .store
            .set_auto_continue_paused(session_id, false)
            .await
            .map_err(engine::map_store)?;
        Ok(())
    }

    /// 扫描当前仍直属、未归档且处于运行/等待态的活跃子会话（仅短持 `lives` 与叶子 `inner` 锁）。
    async fn live_busy_attached_children(&self, parent_id: &str) -> Vec<Arc<LiveSession>> {
        let snapshot: Vec<Arc<LiveSession>> = self.lives.lock().await.values().cloned().collect();
        let mut busy_children = Vec::new();
        for live in snapshot {
            let state = live.inner.lock().await;
            if state.session.parent_id.as_deref() == Some(parent_id)
                && !state.session.archived
                && is_busy(state.session.status)
            {
                busy_children.push(Arc::clone(&live));
            }
        }
        busy_children
    }
}

/// 在调用方已持有 `live.action` 锁的前提下打断单个会话。
async fn interrupt_live_locked(
    engine: &Engine,
    live: &LiveSession,
    expected_parent: Option<&str>,
    pause_auto_continue: bool,
) -> Result<(), SessionError> {
    let (session_id, driver, turn_id) = {
        let state = live.inner.lock().await;
        if let Some(parent_id) = expected_parent
            && state.session.parent_id.as_deref() != Some(parent_id)
        {
            return Err(SessionError::InvalidInput(format!(
                "子会话 {} 不属于当前父会话，无权停止",
                state.session.id
            )));
        }
        if state.session.archived {
            return Err(SessionError::Archived);
        }
        if !is_busy(state.session.status) {
            return Err(SessionError::Idle);
        }
        if state.driver.is_none() && !state.cold_launching {
            return Err(SessionError::Provider("没有活跃的驱动会话".into()));
        }
        (
            state.session.id.clone(),
            state.driver.clone(),
            state.turn_id.clone(),
        )
    };

    let was_paused = if pause_auto_continue {
        let prev = engine
            .store
            .is_auto_continue_paused(&session_id)
            .await
            .map_err(engine::map_store)?;
        if !prev {
            engine
                .store
                .set_auto_continue_paused(&session_id, true)
                .await
                .map_err(engine::map_store)?;
        }
        prev
    } else {
        true
    };

    let restored_queue = {
        let mut state = live.inner.lock().await;
        state.hold_queue = true;
        if let Some(promoted) = state.promoted_next.take() {
            state.queue.push_front(promoted);
            Some(queue_snapshot(&state.queue))
        } else {
            None
        }
    };
    if let Some(queue) = restored_queue {
        let _ = engine::publish(engine, Some(&session_id), Event::QueueUpdated { queue }).await;
    }
    let Some(driver) = driver else {
        // 处于冷启动预热阶段尚未发往驱动：直接本地收口为已打断，后台预热完成后核对 turn_id 自动放弃。
        if let Some(finished) = live.inner.lock().await.finish_turn_state(false, true) {
            let _ = engine::persist(engine, &finished.session).await;
            let _ = engine::publish_session(engine, &finished.session).await;
            let _ = crate::sessions::collab::publish_turn_finished(
                engine, &finished, false, true, None, None, None, None,
            )
            .await;
        }
        return Ok(());
    };
    if let Err(err) = driver.interrupt().await {
        let mut state = live.inner.lock().await;
        if state.turn_id == turn_id {
            state.hold_queue = false;
        }
        drop(state);
        if pause_auto_continue && !was_paused {
            let _ = engine
                .store
                .set_auto_continue_paused(&session_id, false)
                .await;
        }
        return Err(provider_err(err));
    }
    Ok(())
}

/// 忙态提升指定排队消息：持有 `live.action` 时请求打断当前轮次并挂载 `promoted_next`，
/// 待 `on_turn_finished` 收尾后立即以普通对话轮次启动，期间绝不丢失消息。
async fn promote_busy_locked(
    engine: &Engine,
    live: &Arc<LiveSession>,
    queue_id: &str,
) -> Result<(), SessionError> {
    let (driver, turn_id, prev_hold_queue) = {
        let mut state = live.inner.lock().await;
        if state.driver.is_none() && !state.cold_launching {
            return Err(SessionError::Provider("没有活跃的驱动会话".into()));
        }
        let prev_hold_queue = state.hold_queue;
        state.hold_queue = true;
        (state.driver.clone(), state.turn_id.clone(), prev_hold_queue)
    };
    if let Some(driver) = driver {
        if let Err(err) = driver.interrupt().await {
            let mut state = live.inner.lock().await;
            if state.turn_id == turn_id {
                state.hold_queue = prev_hold_queue;
            }
            return Err(provider_err(err));
        }
        let (sid, queue) = {
            let mut state = live.inner.lock().await;
            let Some(pos) = state.queue.iter().position(|item| item.id == queue_id) else {
                return Err(SessionError::NotFound(queue_id.to_owned()));
            };
            let Some(item) = state.queue.remove(pos) else {
                return Err(SessionError::NotFound(queue_id.to_owned()));
            };
            if let Some(prev) = state.promoted_next.replace(item) {
                state.queue.push_front(prev);
            }
            (state.session.id.clone(), queue_snapshot(&state.queue))
        };
        engine::publish(engine, Some(&sid), Event::QueueUpdated { queue }).await?;
        return Ok(());
    }
    // 驱动仍在冷启动中：先取走目标队列项、打断当前冷启动轮次并直接用新轮次接续预热。
    let (sid, queue, item) = {
        let mut state = live.inner.lock().await;
        let Some(pos) = state.queue.iter().position(|item| item.id == queue_id) else {
            state.hold_queue = prev_hold_queue;
            return Err(SessionError::NotFound(queue_id.to_owned()));
        };
        let Some(item) = state.queue.remove(pos) else {
            state.hold_queue = prev_hold_queue;
            return Err(SessionError::NotFound(queue_id.to_owned()));
        };
        (state.session.id.clone(), queue_snapshot(&state.queue), item)
    };
    engine::publish(engine, Some(&sid), Event::QueueUpdated { queue }).await?;
    if let Some(finished) = live.inner.lock().await.finish_turn_state(false, true) {
        let _ = engine::persist(engine, &finished.session).await;
        let _ = engine::publish_session(engine, &finished.session).await;
        let _ = crate::sessions::collab::publish_turn_finished(
            engine, &finished, false, true, None, None, None, None,
        )
        .await;
    }
    let (next_turn_id, user_input_seq, _) = crate::sessions::turn::reserve_cold_chat_turn(
        engine,
        live,
        &item.text,
        item.images.clone(),
        false,
    )
    .await?;
    let engine_bg = engine.clone();
    let live_bg = Arc::clone(live);
    tokio::spawn(async move {
        crate::sessions::handoff::complete_cold_chat_turn(
            engine_bg,
            live_bg,
            next_turn_id,
            user_input_seq,
            item.text,
            item.images,
        )
        .await;
    });
    Ok(())
}
