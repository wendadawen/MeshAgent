//! 归档与恢复：串行停机、按主会话级联并发布状态；Hub 不自动提交、清理或删除 Git 目录与分支。

use std::sync::{Arc, Weak};

use mesh_protocol::{Event, Session, SessionStatus};
use tokio::sync::Mutex;

use super::engine::{self, now_ms};
use super::{SessionError, SessionManager};

enum ArchiveAction {
    RejectChild,
    AlreadyArchived(Box<Session>),
    Proceed,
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
            let parent = self.set_archived(session_id, false, false).await?;
            let children = self
                .engine
                .store
                .list_child_sessions(session_id, true)
                .await
                .map_err(engine::map_store)?;
            let mut first_err = None;
            for child in children.into_iter().filter(|c| c.archived) {
                if let Err(err) = self.set_archived(&child.id, false, true).await {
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

        // 归档必须随主：先在主会话锁内拒绝子会话直归档并停主，再逐一在子锁内级联归档直属子会话，
        // 单个子项失败继续清理其余子项并在末尾如实报错，最后单事务闭合/标记全部协作轮次已处理；旧目录与工作区原样保留。
        let parent = self.set_archived(session_id, true, false).await?;
        let children = self
            .engine
            .store
            .list_child_sessions(session_id, false)
            .await
            .map_err(engine::map_store)?;
        let mut first_err = None;
        for child in &children {
            if let Err(err) = self.set_archived(&child.id, true, true).await {
                tracing::warn!(child_id = %child.id, "级联归档子会话失败: {err}");
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        if let Err(err) = self
            .engine
            .store
            .close_and_handle_parent_collab_turns(session_id, now_ms())
            .await
            .map_err(engine::map_store)
        {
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

    async fn set_archived(
        &self,
        session_id: &str,
        archived: bool,
        is_cascade: bool,
    ) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        if !archived {
            let plan = {
                let state = live.inner.lock().await;
                if !is_cascade && state.session.parent_id.is_some() {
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
            live.inner.lock().await.session = next.clone();
            let publish_result = engine::publish_session(&self.engine, &next).await;
            self.evict_idle_live_if_unshared(session_id, &live).await;
            publish_result?;
            return Ok(next);
        }

        let check = {
            let state = live.inner.lock().await;
            if !is_cascade && state.session.parent_id.is_some() {
                ArchiveAction::RejectChild
            } else if state.session.archived {
                ArchiveAction::AlreadyArchived(Box::new(state.session.clone()))
            } else {
                ArchiveAction::Proceed
            }
        };
        match check {
            ArchiveAction::RejectChild => {
                self.evict_idle_live_if_unshared(session_id, &live).await;
                return Err(SessionError::InvalidInput(
                    "子会话随主会话一起归档，不能单独归档".into(),
                ));
            }
            ArchiveAction::AlreadyArchived(current) => {
                self.evict_idle_live_if_unshared(session_id, &live).await;
                return Ok(*current);
            }
            ArchiveAction::Proceed => {}
        }
        let _ = live.force_stop().await;
        let (next, had_queue, interrupted) = {
            let mut state = live.inner.lock().await;
            let interrupted = state.finish_turn_state(false, true);
            let had_queue = !state.queue.is_empty() || state.promoted_next.is_some();
            state.queue.clear();
            state.system_queue.clear();
            state.promoted_next = None;
            state.pending.clear();
            state.pending_questions.clear();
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
        live.inner.lock().await.session = next.clone();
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
        if !live.inner.lock().await.is_evictable() {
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
}
