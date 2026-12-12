//! 归档时串行处理会话停机、隔离目录收尾和归档状态发布。

use std::path::{Path, PathBuf};

use mesh_protocol::{CollabTurnStatus, Event, Session, SessionStatus};

use super::engine::{self, now_ms};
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
        let current = self.load_session(session_id).await?;
        if !archived {
            if current.parent_id.is_some() {
                return Err(SessionError::InvalidInput(
                    "子会话随主会话一起恢复，不能单独恢复".into(),
                ));
            }
            let parent = self.set_archived(session_id, false).await?;
            let children = self
                .engine
                .store
                .list_child_sessions(session_id, true)
                .await
                .map_err(engine::map_store)?;
            for child in children.into_iter().filter(|c| c.archived) {
                if let Err(err) = self.set_archived(&child.id, false).await {
                    tracing::warn!(child_id = %child.id, "级联恢复子会话失败: {err}");
                }
            }
            return Ok(parent);
        }
        if current.archived {
            return Ok(current);
        }
        if current.parent_id.is_some() {
            return self.archive_child(session_id, git).await;
        }

        // 只由归档指令触发级联。停主并归档直属未归档子会话，再闭合/标记全部协作轮次已处理。
        let parent = self.set_archived(session_id, true).await?;
        let children = self
            .engine
            .store
            .list_child_sessions(session_id, false)
            .await
            .map_err(engine::map_store)?;
        for child in &children {
            // 每个失败单独通知，其他子会话仍要收尾。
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
        if let Err(err) = self.archive_child(&child.id, git).await {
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
    ) -> Result<Session, SessionError> {
        let live = self.lives.lock().await.get(session_id).cloned();
        let Some(live) = live else {
            return self
                .mutate(session_id, move |session| {
                    session.archived = archived;
                    session.status = SessionStatus::Idle;
                    session.unread = false;
                    if archived {
                        session.pinned_at = None;
                    }
                })
                .await;
        };
        let _action = live.action.lock().await;
        if !archived {
            let session = {
                let mut state = live.inner.lock().await;
                state.session.archived = false;
                state.session.status = SessionStatus::Idle;
                state.session.unread = false;
                state.session.updated_at = now_ms();
                state.session.clone()
            };
            engine::persist(&self.engine, &session).await?;
            engine::publish_session(&self.engine, &session).await?;
            return Ok(session);
        }

        let request = live
            .inner
            .lock()
            .await
            .pending
            .iter()
            .find(|r| r.history == Some(true))
            .map(|r| r.id.clone());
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
        self.lives.lock().await.remove(session_id);
        Ok(session)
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

    /// 手动、级联和工具归档共用同一个入口。停机后先保存改动，再宣布归档成功。
    async fn archive_child(
        &self,
        session_id: &str,
        git: &dyn GitOps,
    ) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        let child = live.inner.lock().await.session.clone();
        if child.archived {
            return Ok(child);
        }
        if child.parent_id.is_none() {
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
        self.lives.lock().await.remove(session_id);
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
