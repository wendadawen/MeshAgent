//! 归档时串行处理会话停机、隔离目录收尾和归档状态发布。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mesh_protocol::{CollabTurnStatus, Event, Session, SessionStatus};

use super::engine::{self, now_ms};
use super::live::is_busy;
use super::{SessionError, SessionManager};
use crate::storage::StoreError;
use crate::workspace::GitOps;

impl SessionManager {
    pub(crate) fn child_worktree_dir(&self, child_id: &str) -> PathBuf {
        self.engine
            .data_dir
            .join("sessions")
            .join(child_id)
            .join("worktree")
    }

    pub async fn archive_session(
        &self,
        session_id: &str,
        archived: bool,
        git: &dyn GitOps,
    ) -> Result<Session, SessionError> {
        if !archived {
            let parent = self.set_archived(session_id, false, None).await?;
            let children = self
                .engine
                .store
                .list_child_sessions(session_id, true)
                .await
                .map_err(engine::map_store)?;
            for child in children.into_iter().filter(|c| c.archived) {
                if let Err(err) = self.set_archived(&child.id, false, Some(session_id)).await {
                    tracing::warn!(child_id = %child.id, "级联恢复子会话失败: {err}");
                }
            }
            return Ok(parent);
        }
        let current = self.load_session(session_id).await?;
        if current.archived {
            return Ok(current);
        }
        if current.parent_id.is_some() {
            return self.archive_child(session_id, None, git).await;
        }

        // 只由归档指令触发级联。停主并归档直属未归档子会话，再闭合/标记全部协作轮次已处理。
        let parent = self.set_archived(session_id, true, None).await?;
        let children = self
            .engine
            .store
            .list_child_sessions(session_id, false)
            .await
            .map_err(engine::map_store)?;
        for child in &children {
            // 每个失败单独通知，其他子会话仍要收尾；子会话若已脱离则在锁内跳过。
            let _ = self.archive_managed_child(child, git).await;
        }
        self.mark_parent_collab_turns_handled(session_id).await?;
        Ok(parent)
    }

    /// 父会话和工具代为归档时，用户没有直接发起子会话请求，需要单独通知。
    pub(crate) async fn archive_managed_child(
        &self,
        child: &Session,
        git: &dyn GitOps,
    ) -> Result<(), String> {
        if let Err(err) = self
            .archive_child(&child.id, child.parent_id.as_deref(), git)
            .await
        {
            let detail = err.to_string();
            tracing::warn!(child_id = %child.id, "子会话归档失败: {detail}");
            if let Err(err) = self
                .publish_global(Event::ChildArchiveFailed {
                    child_id: child.id.clone(),
                    title: child.title.clone(),
                    detail: detail.clone(),
                })
                .await
            {
                tracing::warn!("推送子会话归档错误失败: {err}");
            }
            return Err(detail);
        }
        Ok(())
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
            let (changed, session) = {
                let mut state = live.inner.lock().await;
                if let Some(parent_id) = expected_parent {
                    if state.session.parent_id.as_deref() != Some(parent_id)
                        || !state.session.archived
                    {
                        (false, state.session.clone())
                    } else {
                        state.session.archived = false;
                        state.session.status = SessionStatus::Idle;
                        state.session.unread = false;
                        state.session.updated_at = now_ms();
                        (true, state.session.clone())
                    }
                } else if state.session.parent_id.is_some() {
                    return Err(SessionError::InvalidInput(
                        "子会话随主会话一起恢复，不能单独恢复".into(),
                    ));
                } else {
                    state.session.archived = false;
                    state.session.status = SessionStatus::Idle;
                    state.session.unread = false;
                    state.session.updated_at = now_ms();
                    (true, state.session.clone())
                }
            };
            if changed {
                engine::persist(&self.engine, &session).await?;
                engine::publish_session(&self.engine, &session).await?;
            }
            self.evict_idle_live_if_unshared(session_id, &live).await;
            return Ok(session);
        }

        let (already_archived, current, request) = {
            let state = live.inner.lock().await;
            let request = state
                .pending
                .iter()
                .find(|r| r.history == Some(true))
                .map(|r| r.id.clone());
            (state.session.archived, state.session.clone(), request)
        };
        if already_archived {
            self.evict_idle_live_if_unshared(session_id, &live).await;
            return Ok(current);
        }
        if let Some(request) = request {
            super::history::resolve_locked(&self.engine, &live, &request, None).await?;
        }
        let _ = live.force_stop().await;
        let (session, had_queue, interrupted) = {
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
            state.session.archived = true;
            state.session.pinned_at = None;
            state.session.unread = false;
            state.session.status = SessionStatus::Idle;
            state.session.process_alive = false;
            state.session.updated_at = now_ms();
            (state.session.clone(), had_queue, interrupted)
        };
        engine::persist(&self.engine, &session).await?;
        engine::publish_session(&self.engine, &session).await?;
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
                    external_id: session.external_id.clone(),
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
        self.remove_live_if_same(session_id, &live).await;
        Ok(session)
    }

    async fn remove_live_if_same(&self, session_id: &str, live: &Arc<super::live::LiveSession>) {
        let mut lives = self.lives.lock().await;
        if lives
            .get(session_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, live))
        {
            lives.remove(session_id);
        }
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

    /// 手动、级联和工具归档共用同一个入口。持子锁核对归属，停机后先保存改动，再宣布归档成功。
    async fn archive_child(
        &self,
        session_id: &str,
        expected_parent: Option<&str>,
        git: &dyn GitOps,
    ) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        let child = live.inner.lock().await.session.clone();
        if child.archived {
            self.evict_idle_live_if_unshared(session_id, &live).await;
            return Ok(child);
        }
        if let Some(parent_id) = expected_parent {
            if child.parent_id.as_deref() != Some(parent_id) {
                return Ok(child);
            }
        } else if child.parent_id.is_none() {
            return Err(SessionError::InvalidInput(
                "只能对下属子会话执行此操作".into(),
            ));
        }
        let _ = live.force_stop().await;
        let saved = self.save_child_worktree(&child, git).await;
        let (updated, had_queue, interrupted) = {
            let mut state = live.inner.lock().await;
            let interrupted = state
                .turn_id
                .is_some()
                .then(|| state.finish_turn_state(false, true));
            let had_queue = saved.is_ok() && !state.queue.is_empty();
            if saved.is_ok() {
                state.queue.clear();
                state.system_queue.clear();
            }
            state.pending.clear();
            state.pending_questions.clear();
            state.pending_handoff = None;
            state.in_flight_handoff = None;
            state.hold_queue = !state.queue.is_empty();
            state.session.archived = saved.is_ok();
            state.session.unread = false;
            state.session.pinned_at = None;
            state.session.status = SessionStatus::Idle;
            state.session.process_alive = false;
            state.session.updated_at = now_ms();
            (state.session.clone(), had_queue, interrupted)
        };
        engine::persist(&self.engine, &updated).await?;
        engine::publish_session(&self.engine, &updated).await?;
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
                    external_id: updated.external_id.clone(),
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
        saved?;
        self.remove_live_if_same(session_id, &live).await;
        Ok(updated)
    }

    async fn save_child_worktree(
        &self,
        child: &Session,
        git: &dyn GitOps,
    ) -> Result<(), SessionError> {
        let (Some(branch), Some(parent_id)) = (&child.worktree_branch, &child.parent_id) else {
            return Ok(());
        };
        let parent = self.get_session(parent_id).await?;
        let dir = parent
            .cwd
            .ok_or_else(|| SessionError::Workspace("父会话缺少项目目录".into()))?;
        let root = git
            .repo_root(Path::new(&dir))
            .await
            .map_err(|err| SessionError::Workspace(err.to_string()))?
            .ok_or_else(|| SessionError::Workspace("无法定位父会话的 Git 仓库".into()))?;
        let worktree = self.child_worktree_dir(&child.id);
        git.remove_worktree(&root, &worktree, branch, false)
            .await
            .map_err(|err| {
                SessionError::Workspace(format!(
                    "{err}；工作目录：{}，分支：{branch}",
                    worktree.display()
                ))
            })
    }
}
