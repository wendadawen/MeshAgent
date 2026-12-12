//! 归档与恢复：串行停机、按主会话级联并发布状态；Hub 不自动提交、清理或删除 Git 目录与分支。

use std::sync::{Arc, Weak};

use mesh_protocol::{CollabTurnStatus, Event, Session, SessionStatus};
use tokio::sync::Mutex;

use super::engine::{self, now_ms};
use super::live::is_busy;
use super::{SessionError, SessionManager};
use crate::storage::StoreError;

enum ArchiveAction {
    RejectChild,
    Skip(Session),
    AlreadyArchived(Session),
    Proceed(Option<String>),
}

impl SessionManager {
    /// 按主会话粒度串行归档或恢复顶层会话并级联直属子会话；禁止直接归档/恢复附属子会话。
    /// 不同主会话互不阻塞，且绝不跨主/子同时持双 `action` 锁；归档全程不执行任何 Git 写入或目录清理。
    pub async fn archive_session(
        &self,
        session_id: &str,
        archived: bool,
    ) -> Result<Session, SessionError> {
        let archive_lock = self.archive_lock(session_id).await;
        let result = {
            let _archive_guard = archive_lock.lock().await;
            self.archive_session_serialized(session_id, archived).await
        };
        drop(archive_lock);
        self.prune_archive_lock(session_id).await;
        result
    }

    async fn archive_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.archive_locks.lock().await;
        if let Some(existing) = locks.get(session_id).and_then(Weak::upgrade) {
            return existing;
        }
        locks.retain(|_, weak| weak.strong_count() > 0);
        let lock = Arc::new(Mutex::new(()));
        locks.insert(session_id.to_owned(), Arc::downgrade(&lock));
        lock
    }

    async fn prune_archive_lock(&self, session_id: &str) {
        let mut locks = self.archive_locks.lock().await;
        if locks
            .get(session_id)
            .is_some_and(|weak| weak.strong_count() == 0)
        {
            locks.remove(session_id);
        }
    }

    async fn archive_session_serialized(
        &self,
        session_id: &str,
        archived: bool,
    ) -> Result<Session, SessionError> {
        if !archived {
            let parent = self.set_archived(session_id, false, None).await?;
            let children = self
                .engine
                .store
                .list_child_sessions(session_id, true)
                .await
                .map_err(engine::map_store)?;
            let mut first_err = None;
            for child in children.into_iter().filter(|c| c.archived) {
                if let Err(err) = self.set_archived(&child.id, false, Some(session_id)).await {
                    tracing::warn!(child_id = %child.id, "级联恢复子会话失败: {err}");
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
            if let Some(err) = first_err {
                return Err(err);
            }
            return Ok(parent);
        }

        // 归档必须随主：先在主会话锁内拒绝子会话直归档并停主，再逐一在子锁内按归属级联归档直属子会话，
        // 单个子项失败继续清理其余子项并在末尾如实报错，最后闭合/标记全部协作轮次已处理；旧目录与工作区原样保留。
        let parent = self.set_archived(session_id, true, None).await?;
        let children = self
            .engine
            .store
            .list_child_sessions(session_id, false)
            .await
            .map_err(engine::map_store)?;
        let mut first_err = None;
        for child in &children {
            if let Err(err) = self.archive_attached_child(&child.id, session_id).await {
                tracing::warn!(child_id = %child.id, "级联归档子会话失败: {err}");
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        if let Err(err) = self.mark_parent_collab_turns_handled(session_id).await {
            tracing::warn!(session_id, "归档闭合协作轮次失败: {err}");
            if first_err.is_none() {
                first_err = Some(err);
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(parent)
    }

    /// 级联归档仍直属指定父会话的子会话；在子会话 `action` 锁内复核归属，已脱离则直接跳过。
    pub(crate) async fn archive_attached_child(
        &self,
        child_id: &str,
        parent_id: &str,
    ) -> Result<Session, SessionError> {
        self.set_archived(child_id, true, Some(parent_id)).await
    }

    async fn set_archived(
        &self,
        session_id: &str,
        archived: bool,
        expected_parent: Option<&str>,
    ) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        if !archived {
            let plan = {
                let state = live.inner.lock().await;
                if let Some(parent_id) = expected_parent {
                    if state.session.parent_id.as_deref() != Some(parent_id)
                        || !state.session.archived
                    {
                        Ok(None)
                    } else {
                        let mut next = state.session.clone();
                        next.archived = false;
                        next.status = SessionStatus::Idle;
                        next.unread = false;
                        next.updated_at = now_ms();
                        Ok(Some(next))
                    }
                } else if state.session.parent_id.is_some() {
                    Err(SessionError::InvalidInput(
                        "子会话随主会话一起恢复，不能单独恢复".into(),
                    ))
                } else if !state.session.archived {
                    Ok(None)
                } else {
                    let mut next = state.session.clone();
                    next.archived = false;
                    next.status = SessionStatus::Idle;
                    next.unread = false;
                    next.updated_at = now_ms();
                    Ok(Some(next))
                }
            };
            let next = match plan {
                Ok(Some(next)) => next,
                Ok(None) => {
                    let current = live.inner.lock().await.session.clone();
                    self.evict_idle_live_if_unshared(session_id, &live).await;
                    return Ok(current);
                }
                Err(err) => {
                    self.evict_idle_live_if_unshared(session_id, &live).await;
                    return Err(err);
                }
            };
            if let Err(err) = engine::persist(&self.engine, &next).await {
                self.evict_idle_live_if_unshared(session_id, &live).await;
                return Err(err);
            }
            {
                let mut state = live.inner.lock().await;
                state.session = next.clone();
            }
            let publish_result = engine::publish_session(&self.engine, &next).await;
            self.evict_idle_live_if_unshared(session_id, &live).await;
            publish_result?;
            return Ok(next);
        }

        let check = {
            let state = live.inner.lock().await;
            if let Some(parent_id) = expected_parent {
                if state.session.parent_id.as_deref() != Some(parent_id) {
                    ArchiveAction::Skip(state.session.clone())
                } else if state.session.archived {
                    ArchiveAction::AlreadyArchived(state.session.clone())
                } else {
                    let request = state
                        .pending
                        .iter()
                        .find(|r| r.history == Some(true))
                        .map(|r| r.id.clone());
                    ArchiveAction::Proceed(request)
                }
            } else if state.session.parent_id.is_some() {
                ArchiveAction::RejectChild
            } else if state.session.archived {
                ArchiveAction::AlreadyArchived(state.session.clone())
            } else {
                let request = state
                    .pending
                    .iter()
                    .find(|r| r.history == Some(true))
                    .map(|r| r.id.clone());
                ArchiveAction::Proceed(request)
            }
        };
        let request = match check {
            ArchiveAction::RejectChild => {
                self.evict_idle_live_if_unshared(session_id, &live).await;
                return Err(SessionError::InvalidInput(
                    "子会话随主会话一起归档，不能单独归档".into(),
                ));
            }
            ArchiveAction::Skip(current) | ArchiveAction::AlreadyArchived(current) => {
                self.evict_idle_live_if_unshared(session_id, &live).await;
                return Ok(current);
            }
            ArchiveAction::Proceed(request) => request,
        };
        if let Some(request) = request {
            super::history::resolve_locked(&self.engine, &live, &request, None).await?;
        }
        let _ = live.force_stop().await;
        let (next, had_queue, interrupted) = {
            let mut state = live.inner.lock().await;
            let interrupted = state
                .turn_id
                .is_some()
                .then(|| state.finish_turn_state(false, true));
            let had_queue = !state.queue.is_empty();
            state.queue.clear();
            state.system_queue.clear();
            state.pending.clear();
            state.pending_questions.clear();
            state.pending_handoff = None;
            state.in_flight_handoff = None;
            state.hold_queue = false;
            state.session.status = SessionStatus::Idle;
            state.session.process_alive = false;
            let mut next = state.session.clone();
            next.archived = true;
            next.pinned_at = None;
            next.unread = false;
            next.updated_at = now_ms();
            (next, had_queue, interrupted)
        };
        // 先落盘再改写内存归档位，确保写盘失败时不出现“内存已归档、库未归档”而阻断重试。
        engine::persist(&self.engine, &next).await?;
        {
            let mut state = live.inner.lock().await;
            state.session = next.clone();
        }
        let publish_result = async {
            engine::publish_session(&self.engine, &next).await?;
            if let Some(turn) = interrupted {
                engine::publish(
                    &self.engine,
                    Some(session_id),
                    Event::TurnFinished {
                        turn_id: turn.turn_id,
                        ok: false,
                        interrupted: true,
                        error: None,
                        duration_ms: turn.duration_ms,
                        wait_ms: turn.wait_ms,
                        model: Some(turn.model_label),
                        provider: Some(turn.provider),
                        external_id: next.external_id.clone(),
                        usage: None,
                    },
                )
                .await?;
            }
            if had_queue {
                engine::publish(
                    &self.engine,
                    Some(session_id),
                    Event::QueueUpdated { queue: Vec::new() },
                )
                .await?;
            }
            Ok::<(), SessionError>(())
        }
        .await;
        self.evict_idle_live_if_unshared(session_id, &live).await;
        publish_result?;
        Ok(next)
    }

    async fn evict_idle_live_if_unshared(
        &self,
        session_id: &str,
        live: &Arc<super::live::LiveSession>,
    ) {
        let can_evict = {
            let st = live.inner.lock().await;
            st.driver.is_none()
                && !is_busy(st.session.status)
                && st.queue.is_empty()
                && st.system_queue.is_empty()
                && st.pending.is_empty()
                && st.pending_questions.is_empty()
                && st.pending_handoff.is_none()
        };
        if !can_evict {
            return;
        }
        let mut lives = self.lives.lock().await;
        if Arc::strong_count(live) == 2
            && lives
                .get(session_id)
                .is_some_and(|cur| Arc::ptr_eq(cur, live))
        {
            lives.remove(session_id);
        }
    }

    /// 顶层会话归档时闭合遗留运行中协作轮次并全部标记已处理，防止恢复后重新唤醒主对话。
    async fn mark_parent_collab_turns_handled(&self, parent_id: &str) -> Result<(), SessionError> {
        let unhandled = self
            .engine
            .store
            .list_collab_turns(parent_id, None, true)
            .await
            .map_err(engine::map_store)?;
        if unhandled.is_empty() {
            return Ok(());
        }
        let now = now_ms();
        let mut terminal_ids = Vec::new();
        for mut turn in unhandled {
            if turn.status == CollabTurnStatus::Running {
                let last_child_seq = self
                    .engine
                    .store
                    .list_session_events_before(&turn.child_id, None, 1)
                    .await
                    .map_err(engine::map_store)?
                    .last()
                    .map_or(0, |env| env.seq);
                let fallback_end = last_child_seq.max(turn.start_seq.unwrap_or(0));
                turn.status = CollabTurnStatus::Interrupted;
                turn.end_seq = turn.end_seq.or(Some(fallback_end));
                turn.handled_at = Some(now);
                turn.finished_at = turn.finished_at.or(Some(now));
                match self.engine.store.upsert_collab_turn(&turn).await {
                    Ok(_) => {}
                    Err(StoreError::Conflict(_)) => {
                        terminal_ids.push(turn.turn_id);
                    }
                    Err(err) => return Err(engine::map_store(err)),
                }
            } else {
                terminal_ids.push(turn.turn_id);
            }
        }
        if !terminal_ids.is_empty() {
            self.engine
                .store
                .mark_collab_turns_handled(parent_id, &terminal_ids, now)
                .await
                .map_err(engine::map_store)?;
        }
        Ok(())
    }
}
