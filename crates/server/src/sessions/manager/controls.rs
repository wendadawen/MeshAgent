//! 会话控制原语：切换 Agent、排队提升、普通停止、停止全部与协作自动继续暂停/恢复。

use std::sync::Arc;

use mesh_protocol::{Event, ProviderKind, Session, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{LiveSession, is_busy, provider_err, queue_snapshot};
use crate::sessions::manager::SessionManager;
use crate::sessions::records::resolve_provider_model;
use crate::sessions::turn::{begin_chat_turn, spawn_cold_chat_turn};
use crate::storage::AgentProfile;

/// 会话中途切换 Agent 的入参。
pub struct SwitchAgentParams {
    pub session_id: String,
    pub provider: ProviderKind,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
    pub context_tier: Option<String>,
}

/// `interrupt_session_all` 第一阶段（父锁内确认并确立暂停）的阶段结果。
pub(super) struct PreparedInterruptAll {
    first_err: Option<SessionError>,
    busy_children: Vec<Arc<LiveSession>>,
}

impl SessionManager {
    /// 同会话直接切换执行 Agent 或模型（仅空闲/出错态允许），各自保留并自动恢复对应原生线程。
    pub async fn switch_session_agent(
        &self,
        params: SwitchAgentParams,
    ) -> Result<Session, SessionError> {
        let live = self.live_for(&params.session_id).await?;
        let _action = live.action.lock().await;
        let prev = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if is_busy(state.session.status) || !state.queue.is_empty() {
                return Err(SessionError::Busy);
            }
            state.session.clone()
        };

        let mut profiles = self
            .engine
            .store
            .get_agent_profiles(&prev.id)
            .await
            .map_err(engine::map_store)?;
        let saved = profiles
            .iter()
            .find(|profile| profile.provider == params.provider);
        let default_profile = saved.filter(|_| params.model.is_none());
        let (model, effort, fast, thinking, context_tier) = resolve_provider_model(
            &self.engine.providers,
            params.provider,
            params
                .model
                .or_else(|| default_profile.map(|profile| profile.model.clone())),
            params
                .effort
                .or_else(|| default_profile.and_then(|profile| profile.effort.clone())),
            default_profile.map_or(params.fast, |profile| profile.fast),
            default_profile.map_or(params.thinking, |profile| profile.thinking),
            params
                .context_tier
                .or_else(|| default_profile.and_then(|profile| profile.context_tier.clone())),
        )
        .await?;

        if prev.provider == params.provider
            && prev.model == model
            && prev.effort == effort
            && prev.fast == fast
            && prev.thinking == thinking
            && prev.context_tier == context_tier
        {
            return Ok(prev);
        }

        let target_external_id = saved
            .filter(|profile| profile.provider != prev.provider)
            .and_then(|profile| profile.external_id.clone());
        let resumed = target_external_id.is_some();

        profiles.retain(|profile| profile.provider != prev.provider);
        profiles.push(AgentProfile {
            provider: prev.provider,
            model: prev.model.clone(),
            effort: prev.effort.clone(),
            fast: prev.fast,
            thinking: prev.thinking,
            context_tier: prev.context_tier.clone(),
            external_id: prev.external_id.clone(),
        });

        let mut updated = prev.clone();
        updated.provider = params.provider;
        updated.model = model.clone();
        updated.effort = effort;
        updated.fast = fast;
        updated.thinking = thinking;
        updated.context_tier = context_tier;
        updated.external_id = target_external_id;
        updated.agent_models = profiles
            .iter()
            .map(|profile| (profile.provider, profile.to_model_pref()))
            .collect();
        updated.context_used = None;
        updated.context_limit = 0;
        updated.status = SessionStatus::Idle;
        updated.process_alive = false;
        updated.updated_at = now_ms();

        // 旧驱动立即分离并在后台异步退出，切换结果和注记在同一事务里落盘。
        let _ = live.detach_driver_async().await;
        let _publish = self.engine.publish_lock.lock().await;
        let events = self
            .engine
            .store
            .save_session_switch_events(
                &updated,
                &profiles,
                vec![
                    Event::SessionUpdated {
                        session: Box::new(updated.clone()),
                    },
                    Event::AgentSwitched {
                        to_provider: params.provider,
                        to_model: model,
                        resumed: Some(resumed),
                    },
                ],
            )
            .await
            .map_err(engine::map_store)?;
        {
            let mut state = live.inner.lock().await;
            state.pending_questions.clear();
            state.session = updated.clone();
        }
        for envelope in events {
            let _ = self.engine.events.send(envelope);
        }
        Ok(updated)
    }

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
            let item = state.take_queued(queue_id)?;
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
        interrupt_live_locked(&self.engine, &live, is_top_level).await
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
        interrupt_live_locked(&self.engine, &live, false).await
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
        let stored = self.stored_session(child_id).await?;
        Self::check_owned_child(&stored, parent_id)?;
        self.ensure_active_top_parent(parent_id).await?;
        Ok(self.lives.lock().await.get(child_id).cloned())
    }

    /// 复核父会话为顶层会话（允许已归档，供只读列表与回执确认复用）。
    pub(in crate::sessions) async fn ensure_top_level_parent(
        &self,
        parent_id: &str,
    ) -> Result<Session, SessionError> {
        let parent = self.get_session(parent_id).await?;
        if parent.parent_id.is_some() {
            return Err(SessionError::InvalidInput("目标会话不是顶层主会话".into()));
        }
        Ok(parent)
    }

    /// 复核父会话未归档且为顶层会话（仅读快照，不持有父 `action` 锁）。
    pub(in crate::sessions) async fn ensure_active_top_parent(
        &self,
        parent_id: &str,
    ) -> Result<Session, SessionError> {
        let parent = self.ensure_top_level_parent(parent_id).await?;
        if parent.archived {
            return Err(SessionError::Archived);
        }
        Ok(parent)
    }

    /// 停止全部：先在父 `action` 锁内按真实状态确认父或未归档直属子会话存在运行中工作，
    /// 再确立暂停并打断父会话；释放父锁后逐一打断已确认及新出现的忙碌直属子会话。
    /// 若已确认忙碌的子项在打断前自然完成，仍保留暂停直到用户主动继续且结果可查；
    /// 释放父锁后不再写回暂停标记，绝不覆盖并发的用户恢复或后续停止。
    pub async fn interrupt_session_all(&self, session_id: &str) -> Result<(), SessionError> {
        let prepared = self.prepare_interrupt_all(session_id).await?;
        self.finish_interrupt_all(prepared).await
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
            interrupt_live_locked(&self.engine, &live, false).await?;
            return Ok(PreparedInterruptAll {
                first_err: None,
                busy_children: Vec::new(),
            });
        }
        let mut busy_children = self.live_busy_attached_children(session_id).await;
        if !busy && busy_children.is_empty() {
            return Err(SessionError::Idle);
        }
        let newly_paused = self
            .engine
            .store
            .try_pause_auto_continue(session_id)
            .await
            .map_err(engine::map_store)?;
        let mut first_err = None;
        if busy {
            // 暂停已由上方在父锁内确立；此处仅打断父执行，并在释放父锁前合并打断期间新出现的忙碌子项。
            let res = interrupt_live_locked(&self.engine, &live, false).await;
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
                    if newly_paused {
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
        prepared: PreparedInterruptAll,
    ) -> Result<(), SessionError> {
        let mut first_err = prepared.first_err;
        for child_live in prepared.busy_children {
            child_live.touch().await;
            let _child_action = child_live.action.lock().await;
            match interrupt_live_locked(&self.engine, &child_live, false).await {
                Ok(()) | Err(SessionError::Idle | SessionError::Archived) => {}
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
    pause_auto_continue: bool,
) -> Result<(), SessionError> {
    let (session_id, driver, turn_id) = {
        let state = live.inner.lock().await;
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

    let newly_paused = if pause_auto_continue {
        engine
            .store
            .try_pause_auto_continue(&session_id)
            .await
            .map_err(engine::map_store)?
    } else {
        false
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
            let _ = engine::persist_and_publish(engine, &finished.session).await;
            let _ = crate::sessions::collab::publish_turn_finished(
                engine, &finished, false, true, None, None, None,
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
        if newly_paused {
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
            let item = state.take_queued(queue_id)?;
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
        let item = match state.take_queued(queue_id) {
            Ok(item) => item,
            Err(err) => {
                state.hold_queue = prev_hold_queue;
                return Err(err);
            }
        };
        (state.session.id.clone(), queue_snapshot(&state.queue), item)
    };
    engine::publish(engine, Some(&sid), Event::QueueUpdated { queue }).await?;
    if let Some(finished) = live.inner.lock().await.finish_turn_state(false, true) {
        let _ = engine::persist_and_publish(engine, &finished.session).await;
        let _ = crate::sessions::collab::publish_turn_finished(
            engine, &finished, false, true, None, None, None,
        )
        .await;
    }
    spawn_cold_chat_turn(engine, live, &item.text, item.images, false).await?;
    Ok(())
}
