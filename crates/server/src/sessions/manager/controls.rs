//! 会话控制原语：普通停止、停止全部、协作自动继续暂停/恢复与子会话脱离独立继续。

use mesh_protocol::{CollabTurnStatus, Event, Session};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::history;
use crate::sessions::live::{LiveSession, is_busy, provider_err};
use crate::sessions::manager::SessionManager;
use crate::storage::StoreError;

impl SessionManager {
    /// 仅打断当前会话的当前执行；顶层会话同步持久化暂停协作自动继续，直到用户主动继续。
    pub async fn interrupt_session(&self, session_id: &str) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let is_top_level = live.inner.lock().await.session.parent_id.is_none();
        interrupt_live_locked(&self.engine, &live, None, is_top_level).await
    }

    /// 停止全部：顶层会话同步持久化暂停协作自动继续，并打断自身及全部仍直属且未归档的忙碌子会话。
    /// 父会话空闲而至少一个直属子会话忙碌时同样成功；不影响已脱离会话、独立会话、后台命令与定时器。
    pub async fn interrupt_session_all(&self, session_id: &str) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;

        let (parent_result, was_paused) = {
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
                return interrupt_live_locked(&self.engine, &live, None, false).await;
            }
            let was_paused = self
                .engine
                .store
                .is_auto_continue_paused(session_id)
                .await
                .map_err(engine::map_store)?;
            let parent_result = if busy {
                // 在自身 action 锁内暂停并打断后立即释放父锁，再逐一打断子会话，避免跨会话锁重入。
                Some(interrupt_live_locked(&self.engine, &live, None, true).await)
            } else {
                None
            };
            (parent_result, was_paused)
        };

        let mut interrupted_count = 0usize;
        let mut paused_set = was_paused;
        let mut first_err: Option<SessionError> = None;

        match parent_result {
            Some(Ok(())) => {
                interrupted_count += 1;
                paused_set = true;
            }
            Some(Err(SessionError::Idle)) | None => {}
            Some(Err(err)) => {
                first_err = Some(err);
            }
        }

        let children = self
            .engine
            .store
            .list_child_sessions(session_id, false)
            .await
            .map_err(engine::map_store)?;

        for child in children {
            let child_live = self.lives.lock().await.get(&child.id).cloned();
            let Some(child_live) = child_live else {
                continue;
            };
            child_live.touch().await;
            let _child_action = child_live.action.lock().await;
            let child_busy = {
                let state = child_live.inner.lock().await;
                state.session.parent_id.as_deref() == Some(session_id)
                    && !state.session.archived
                    && is_busy(state.session.status)
            };
            if !child_busy {
                continue;
            }
            if !paused_set {
                self.engine
                    .store
                    .set_auto_continue_paused(session_id, true)
                    .await
                    .map_err(engine::map_store)?;
                paused_set = true;
            }
            match interrupt_live_locked(&self.engine, &child_live, Some(session_id), false).await {
                Ok(()) => interrupted_count += 1,
                Err(SessionError::Idle | SessionError::Archived) => {}
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        if interrupted_count == 0 {
            if paused_set && !was_paused {
                let _ = self
                    .engine
                    .store
                    .set_auto_continue_paused(session_id, false)
                    .await;
            }
            return match first_err {
                Some(err) => Err(err),
                None => Err(SessionError::Idle),
            };
        }

        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// 将未归档子会话脱离原父会话成为独立普通会话：
    /// 保留原历史、`cwd` 与 `external_id`，不重跑不中断；原子截断旧父可读范围、清空 `parent_id`
    /// 与本轮派发标记，并将遗留的 `awaiting_parent` 提问/审批直接升级给人处理。
    pub async fn detach_session(&self, session_id: &str) -> Result<Session, SessionError> {
        let existing = self.lives.lock().await.get(session_id).cloned();
        let live = match existing {
            Some(live) => live,
            None => {
                let stored = self.load_session(session_id).await?;
                if stored.archived {
                    return Err(SessionError::Archived);
                }
                if stored.parent_id.is_none() {
                    return Err(SessionError::InvalidInput(
                        "仅未归档子会话可单独继续".into(),
                    ));
                }
                self.live_for(session_id).await?
            }
        };
        live.touch().await;
        let _action = live.action.lock().await;

        let parent_id = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            state
                .session
                .parent_id
                .clone()
                .ok_or_else(|| SessionError::InvalidInput("仅未归档子会话可单独继续".into()))?
        };

        let cutoff_seq = self.detach_cutoff_seq(&parent_id, session_id).await?;
        let now = now_ms();
        let detached = self
            .engine
            .store
            .detach_collab_child(&parent_id, session_id, cutoff_seq, now)
            .await
            .map_err(map_detach_store_err)?;

        let (updated, escalated) = {
            let mut state = live.inner.lock().await;
            state.session.parent_id = None;
            state.session.updated_at = detached.updated_at;
            state.dispatched = false;
            state.mcp_dirty = true;
            let mut escalated = Vec::new();
            for item in &mut state.pending {
                if item.awaiting_parent {
                    item.awaiting_parent = false;
                    escalated.push((item.id.clone(), false));
                }
            }
            for item in &mut state.pending_questions {
                if item.awaiting_parent {
                    item.awaiting_parent = false;
                    escalated.push((item.id.clone(), true));
                }
            }
            (state.session.clone(), escalated)
        };

        engine::publish_session(&self.engine, &updated).await?;
        for (request_id, is_question) in escalated {
            engine::publish(
                &self.engine,
                Some(session_id),
                Event::RequestEscalated {
                    request_id,
                    is_question,
                },
            )
            .await?;
        }
        Ok(updated)
    }

    /// 用户主动发消息或提升排队消息后，解除顶层会话的协作自动继续暂停标记。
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

    async fn detach_cutoff_seq(
        &self,
        parent_id: &str,
        child_id: &str,
    ) -> Result<u64, SessionError> {
        let last_child_seq = self
            .engine
            .store
            .list_session_events_before(child_id, None, 1)
            .await
            .map_err(engine::map_store)?
            .last()
            .map_or(0, |env| env.seq);
        let max_open_start = self
            .engine
            .store
            .list_collab_turns(parent_id, Some(child_id), false)
            .await
            .map_err(engine::map_store)?
            .into_iter()
            .filter(|turn| turn.status == CollabTurnStatus::Running || turn.end_seq.is_none())
            .filter_map(|turn| turn.start_seq)
            .max()
            .unwrap_or(0);
        Ok(last_child_seq.max(max_open_start))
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
            return Err(SessionError::Idle);
        }
        if state.session.archived {
            return Err(SessionError::Archived);
        }
        if !is_busy(state.session.status) {
            return Err(SessionError::Idle);
        }
        let Some(driver) = state.driver.clone() else {
            return Err(SessionError::Provider("没有活跃的驱动会话".into()));
        };
        (state.session.id.clone(), driver, state.turn_id.clone())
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

    live.inner.lock().await.hold_queue = true;
    history::cancel_for_turn_locked(engine, live, turn_id.as_deref()).await;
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

fn map_detach_store_err(err: StoreError) -> SessionError {
    match err {
        StoreError::NotFound(message) => SessionError::NotFound(message),
        StoreError::Conflict(message) | StoreError::Codec(message) => {
            SessionError::InvalidInput(message)
        }
        other => SessionError::Storage(other.to_string()),
    }
}
