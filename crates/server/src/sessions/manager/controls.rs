//! 会话控制原语：普通停止、停止全部、协作自动继续暂停/恢复与子会话脱离独立继续。

use std::sync::Arc;
use std::sync::atomic::Ordering;

use mesh_protocol::{CollabTurnStatus, Event, Session};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::history;
use crate::sessions::live::{LiveSession, is_busy, provider_err};
use crate::sessions::manager::SessionManager;
use crate::storage::StoreError;

/// `interrupt_session_all` 在父锁内预先确立暂停时的回滚凭据，防止无可停任务回滚时覆盖并发新写入。
#[derive(Debug, Clone, Copy)]
pub(super) struct PauseClaim {
    token: u64,
    chain: u64,
    prior_paused: bool,
}

impl SessionManager {
    /// 仅打断当前会话的当前执行；顶层会话同步持久化暂停协作自动继续，直到用户主动继续。
    pub async fn interrupt_session(&self, session_id: &str) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let is_top_level = live.inner.lock().await.session.parent_id.is_none();
        if is_top_level {
            self.invalidate_pause_claim(session_id).await;
        }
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

    /// 停止全部：先在父 `action` 锁内确立暂停再释放父锁，逐一打断仍直属且未归档的忙碌子会话，
    /// 避免跨会话持双锁，也避免父空闲到首子之间子完成触发自动继续；无工作时按凭据安全回滚。
    pub async fn interrupt_session_all(&self, session_id: &str) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;

        let (parent_result, claim_token, claim_chain) = {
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
            if !was_paused {
                self.engine
                    .store
                    .set_auto_continue_paused(session_id, true)
                    .await
                    .map_err(engine::map_store)?;
            }
            let (token, chain) = self.claim_pause_all(session_id, was_paused).await;
            let parent_result = if busy {
                // 暂停已由上方在父锁内确立；此处仅打断父执行，随后释放父锁再处理子会话。
                Some(interrupt_live_locked(&self.engine, &live, None, false).await)
            } else {
                None
            };
            (parent_result, token, chain)
        };

        let mut interrupted_count = 0usize;
        let mut first_err: Option<SessionError> = None;

        match parent_result {
            Some(Ok(())) => interrupted_count += 1,
            Some(Err(SessionError::Idle)) | None => {}
            Some(Err(err)) => first_err = Some(err),
        }

        let children = match self
            .engine
            .store
            .list_child_sessions(session_id, false)
            .await
        {
            Ok(list) => list,
            Err(err) => {
                if interrupted_count == 0 {
                    self.rollback_pause_claim(&live, session_id, claim_token)
                        .await;
                } else {
                    self.commit_pause_claim(session_id, claim_chain).await;
                }
                return Err(engine::map_store(err));
            }
        };

        for child in children {
            let child_live = self.lives.lock().await.get(&child.id).cloned();
            let Some(child_live) = child_live else {
                continue;
            };
            child_live.touch().await;
            let _child_action = child_live.action.lock().await;
            match interrupt_live_locked(&self.engine, &child_live, Some(session_id), false).await {
                Ok(()) => interrupted_count += 1,
                Err(
                    SessionError::Idle | SessionError::Archived | SessionError::InvalidInput(_),
                ) => {}
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        if interrupted_count == 0 {
            self.rollback_pause_claim(&live, session_id, claim_token)
                .await;
            return match first_err {
                Some(err) => Err(err),
                None => Err(SessionError::Idle),
            };
        }

        self.commit_pause_claim(session_id, claim_chain).await;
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

    /// 用户主动发消息或提升排队消息后，解除顶层会话的协作自动继续暂停标记（调用方持有 `live.action`）。
    pub(super) async fn clear_auto_continue_paused(
        &self,
        session_id: &str,
        is_top_level: bool,
    ) -> Result<(), SessionError> {
        if !is_top_level {
            return Ok(());
        }
        self.invalidate_pause_claim(session_id).await;
        self.engine
            .store
            .set_auto_continue_paused(session_id, false)
            .await
            .map_err(engine::map_store)?;
        Ok(())
    }

    async fn invalidate_pause_claim(&self, session_id: &str) {
        self.pause_claims.lock().await.remove(session_id);
    }

    async fn claim_pause_all(&self, session_id: &str, was_paused_in_db: bool) -> (u64, u64) {
        let token = self.pause_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut claims = self.pause_claims.lock().await;
        let (chain, prior_paused) = claims
            .get(session_id)
            .map_or((token, was_paused_in_db), |existing| {
                (existing.chain, existing.prior_paused)
            });
        claims.insert(
            session_id.to_owned(),
            PauseClaim {
                token,
                chain,
                prior_paused,
            },
        );
        (token, chain)
    }

    async fn commit_pause_claim(&self, session_id: &str, chain: u64) {
        let mut claims = self.pause_claims.lock().await;
        if claims.get(session_id).is_some_and(|c| c.chain == chain) {
            claims.remove(session_id);
        }
    }

    async fn rollback_pause_claim(&self, live: &LiveSession, session_id: &str, token: u64) {
        let _action = live.action.lock().await;
        let prior_paused = {
            let mut claims = self.pause_claims.lock().await;
            match claims.get(session_id) {
                Some(claim) if claim.token == token => {
                    let prior = claim.prior_paused;
                    claims.remove(session_id);
                    Some(prior)
                }
                _ => None,
            }
        };
        if let Some(false) = prior_paused {
            let _ = self
                .engine
                .store
                .set_auto_continue_paused(session_id, false)
                .await;
        }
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
