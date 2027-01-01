//! 归档与恢复：串行停机、按主会话级联并发布状态；Hub 不自动提交、清理或删除 Git 目录与分支。

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use mesh_protocol::{
    ApprovalDecision, CollabTurn, CollabTurnStatus, DecisionActor, Event, Session, SessionStatus,
};

use super::collab::publish_collab_turn_locked;
use super::engine;
use super::{SessionError, SessionManager};
use crate::storage::StoreError;
use crate::util::now_ms;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArchiveSource {
    Direct,
    Cascade,
    Unstarted,
}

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
        let archive_lock = self.archive_locks.get_or_create(session_id);
        let result = {
            let _archive_guard = archive_lock.lock().await;
            self.archive_session_serialized(session_id, archived).await
        };
        drop(archive_lock);
        self.archive_locks.prune(session_id);
        match result {
            Ok(session) => Ok(self.engine.enrich(session).await),
            Err(err) => Err(err),
        }
    }

    /// 受限入口：校验子会话确属 `parent_id` 后单独归档该直属子会话（供派工失败时回收孤儿子会话），
    /// 与父归档/恢复共用同一把归档锁，不改动父会话；已归档视为成功（幂等）。
    pub async fn archive_owned_child(
        &self,
        parent_id: &str,
        child_id: &str,
    ) -> Result<(), SessionError> {
        let archive_lock = self.archive_locks.get_or_create(parent_id);
        let result = {
            let _archive_guard = archive_lock.lock().await;
            self.archive_owned_child_serialized(parent_id, child_id)
                .await
        };
        drop(archive_lock);
        self.archive_locks.prune(parent_id);
        result
    }

    /// 失败派工仅能回收尚无对话的子会话，检查与写入共用子操作锁。
    pub(crate) async fn archive_unstarted_child(
        &self,
        parent_id: &str,
        child_id: &str,
    ) -> Result<bool, SessionError> {
        let lock = self.archive_locks.get_or_create(parent_id);
        let _archive = lock.lock().await;
        if self.get_session(child_id).await?.parent_id.as_deref() != Some(parent_id) {
            return Err(SessionError::InvalidInput("子会话归属已变更".into()));
        }
        Ok(self
            .set_archived(child_id, true, ArchiveSource::Unstarted)
            .await?
            .archived)
    }

    async fn archive_owned_child_serialized(
        &self,
        parent_id: &str,
        child_id: &str,
    ) -> Result<(), SessionError> {
        let child = self.get_session(child_id).await?;
        if child.parent_id.as_deref() != Some(parent_id) {
            return Err(SessionError::InvalidInput(format!(
                "子会话 {child_id} 不属于当前父会话，无权归档"
            )));
        }
        if !child.archived {
            self.set_archived(child_id, true, ArchiveSource::Cascade)
                .await?;
        }
        self.close_child_collab_turns(parent_id, child_id).await
    }

    /// 闭合单个子会话遗留的 `Running` 协作轮次，并将已终态但未处理的轮次通过 `mark_collab_turns_handled` 标为已处理。
    async fn close_child_collab_turns(
        &self,
        parent_id: &str,
        child_id: &str,
    ) -> Result<(), SessionError> {
        let store = &self.engine.store;
        let turns = store
            .list_collab_turns(parent_id, Some(child_id), true)
            .await
            .map_err(engine::map_store)?;
        if turns.is_empty() {
            return Ok(());
        }
        let now = now_ms();
        let has_open_running = turns
            .iter()
            .any(|t| t.status == CollabTurnStatus::Running && t.end_seq.is_none());
        let child_latest_seq = if has_open_running {
            store
                .list_session_events_before(child_id, None, 1)
                .await
                .map_err(engine::map_store)?
                .last()
                .map_or(0, |env| env.seq)
        } else {
            0
        };
        let mut terminal_ids = Vec::new();
        let mut to_publish = Vec::new();
        let mut first_err = None;
        for turn in turns {
            if turn.status != CollabTurnStatus::Running {
                terminal_ids.push(turn.turn_id);
                continue;
            }
            let turn_id = turn.turn_id.clone();
            let end_seq = turn.end_seq.or_else(|| {
                Some(match turn.start_seq {
                    None => 0,
                    Some(start) => start.max(child_latest_seq),
                })
            });
            let closed = CollabTurn {
                status: CollabTurnStatus::Interrupted,
                end_seq,
                handled_at: Some(now),
                finished_at: turn.finished_at.or(Some(now)),
                ..turn
            };
            match store.upsert_collab_turn(&closed).await {
                Ok(saved) => to_publish.push(saved),
                Err(StoreError::Conflict(reason)) => {
                    tracing::debug!(child_id, %reason, "协作轮次已被并发闭合，改由已处理标记兜底");
                    terminal_ids.push(turn_id);
                }
                Err(err) => {
                    first_err = Some(engine::map_store(err));
                    break;
                }
            }
        }
        if first_err.is_none() && !terminal_ids.is_empty() {
            match store
                .mark_collab_turns_handled(parent_id, &terminal_ids, now)
                .await
            {
                Ok(changed) => to_publish.extend(changed),
                Err(err) => first_err = Some(engine::map_store(err)),
            }
        }
        if !to_publish.is_empty() {
            let guard = self.engine.publish_lock.lock().await;
            for saved in to_publish {
                if let Err(err) = publish_collab_turn_locked(&self.engine, &guard, saved).await {
                    tracing::warn!(child_id, "广播子会话归档后的协作状态更新失败: {err}");
                }
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    async fn latest_archived_event_seq(
        &self,
        session_id: &str,
    ) -> Result<Option<u64>, SessionError> {
        let rows = self
            .engine
            .store
            .list_session_events_range_by_types_desc(
                session_id,
                None,
                None,
                &["session_updated"],
                64,
            )
            .await
            .map_err(engine::map_store)?;
        Ok(rows.into_iter().find_map(|env| match env.event {
            Event::SessionUpdated { session } if session.archived => Some(env.seq),
            _ => None,
        }))
    }

    async fn archive_session_serialized(
        &self,
        session_id: &str,
        archived: bool,
    ) -> Result<Session, SessionError> {
        if !archived {
            // 在解除父归档前记录本次父归档事件序号，精确区分“随父级联归档”与“早先被单独退役归档的子会话”。
            let parent_archive_seq = self.latest_archived_event_seq(session_id).await?;
            let parent = self
                .set_archived(session_id, false, ArchiveSource::Direct)
                .await?;
            let children_with_turns: HashSet<String> = self
                .engine
                .store
                .list_collab_turns(session_id, None, false)
                .await
                .map_err(engine::map_store)?
                .into_iter()
                .map(|turn| turn.child_id)
                .collect();
            let mut first_err = None;
            let mut queue = VecDeque::from([session_id.to_owned()]);
            let mut visited = HashSet::from([session_id.to_owned()]);
            while let Some(cur_id) = queue.pop_front() {
                let children = self
                    .engine
                    .store
                    .list_child_sessions(&cur_id, true)
                    .await
                    .map_err(engine::map_store)?;
                for child in children.into_iter().filter(|c| c.archived) {
                    if !visited.insert(child.id.clone()) {
                        continue;
                    }
                    if cur_id == session_id && !children_with_turns.contains(&child.id) {
                        // 无协作轮次且早于父归档被单独回收（如孤儿子会话或 reserve_turn 半途失败），绝不随父复活。
                        if let Some(p_seq) = parent_archive_seq
                            && let Some(c_seq) = self.latest_archived_event_seq(&child.id).await?
                            && c_seq < p_seq
                        {
                            continue;
                        }
                        let had_dialogue = !self
                            .engine
                            .store
                            .list_session_events_range_by_types(
                                &child.id,
                                None,
                                None,
                                &["user_message", "turn_started"],
                                1,
                            )
                            .await
                            .map_err(engine::map_store)?
                            .is_empty();
                        if !had_dialogue {
                            continue;
                        }
                    }
                    if let Err(err) = self
                        .set_archived(&child.id, false, ArchiveSource::Cascade)
                        .await
                    {
                        tracing::warn!(child_id = %child.id, "级联恢复子会话失败: {err}");
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    } else {
                        queue.push_back(child.id);
                    }
                }
            }
            if let Some(err) = first_err {
                return Err(err);
            }
            return Ok(parent);
        }

        // 归档必须随主：先在主会话锁内拒绝子会话直归档并停主，再逐层 BFS 级联归档全部未归档后代，
        // 单个子项失败继续清理其余子项并在末尾如实报错，最后单事务闭合/标记全部协作轮次已处理；旧目录与工作区原样保留。
        let parent = self
            .set_archived(session_id, true, ArchiveSource::Direct)
            .await?;
        let mut first_err = None;
        let mut queue = VecDeque::from([session_id.to_owned()]);
        let mut visited = HashSet::from([session_id.to_owned()]);
        while let Some(cur_id) = queue.pop_front() {
            let children = self
                .engine
                .store
                .list_child_sessions(&cur_id, true)
                .await
                .map_err(engine::map_store)?;
            for child in children {
                if !visited.insert(child.id.clone()) {
                    continue;
                }
                if !child.archived
                    && let Err(err) = self
                        .set_archived(&child.id, true, ArchiveSource::Cascade)
                        .await
                {
                    tracing::warn!(child_id = %child.id, "级联归档子会话失败: {err}");
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
                queue.push_back(child.id);
            }
        }
        let affected_turn_ids: HashSet<String> = match self
            .engine
            .store
            .list_collab_turns(session_id, None, false)
            .await
            .map_err(engine::map_store)
        {
            Ok(turns) => turns
                .into_iter()
                .filter(|t| t.status == CollabTurnStatus::Running || t.handled_at.is_none())
                .map(|t| t.turn_id)
                .collect(),
            Err(err) => {
                tracing::warn!(session_id, "读取归档前协作轮次列表失败: {err}");
                if first_err.is_none() {
                    first_err = Some(err);
                }
                HashSet::new()
            }
        };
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
        } else if !affected_turn_ids.is_empty() {
            match self
                .engine
                .store
                .list_collab_turns(session_id, None, false)
                .await
                .map_err(engine::map_store)
            {
                Ok(turns) => {
                    let guard = self.engine.publish_lock.lock().await;
                    for turn in turns
                        .into_iter()
                        .filter(|t| affected_turn_ids.contains(&t.turn_id))
                    {
                        if let Err(err) =
                            publish_collab_turn_locked(&self.engine, &guard, turn).await
                        {
                            tracing::warn!(session_id, "广播父会话归档后的协作状态更新失败: {err}");
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(session_id, "读取归档后协作轮次以广播失败: {err}");
                }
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
        source: ArchiveSource,
    ) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        if source == ArchiveSource::Unstarted {
            let owned = {
                let state = live.inner.lock().await;
                state.current_turn.is_some()
                    || !state.queue.is_empty()
                    || !state.system_queue.is_empty()
                    || !state.pending_questions.is_empty()
            };
            if owned
                || !self
                    .engine
                    .store
                    .list_session_events_range_by_types(
                        session_id,
                        None,
                        None,
                        &["turn_started", "user_message", "user_steered"],
                        1,
                    )
                    .await
                    .map_err(engine::map_store)?
                    .is_empty()
            {
                return Ok(live.inner.lock().await.session.clone());
            }
        }
        if !archived {
            let plan = {
                let state = live.inner.lock().await;
                if source == ArchiveSource::Direct && state.session.parent_id.is_some() {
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
            let publish_result = live
                .commit_archive(&self.engine, &next, Vec::new(), false)
                .await
                .map(|(s, _)| s);
            self.evict_idle_live_if_unshared(session_id, &live).await;
            return publish_result;
        }

        let check = {
            let state = live.inner.lock().await;
            if source == ArchiveSource::Direct && state.session.parent_id.is_some() {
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
        // 先构造并原子提交归档快照与全部终态解决事件（含审批/阻塞提问/deferred 异步提问），
        // 落盘成功后再摘除并停止底层驱动，避免 SQLite 失败后运行中会话永久卡死。
        let (next, extra_events) = {
            let state = live.inner.lock().await;
            let mut next = state.session.clone();
            let mut extra_events =
                Vec::with_capacity(2 + state.pending.len() + state.pending_questions.len());
            for ap in &state.pending {
                extra_events.push(Event::ApprovalResolved {
                    approval_id: ap.id.clone(),
                    decision: ApprovalDecision::Deny,
                });
            }
            for q in &state.pending_questions {
                extra_events.push(Event::QuestionResolved {
                    question_id: q.id.clone(),
                    answer: String::new(),
                    resolved_by: DecisionActor::Human,
                });
            }
            if let Some(turn) = state.current_turn.as_ref() {
                if turn.reset_context_on_finish {
                    next.context_used = None;
                    next.context_limit = 0;
                }
                if turn
                    .compact
                    .as_ref()
                    .is_some_and(|compact| !compact.measured_post && compact.boundary_emitted)
                {
                    next.context_used = None;
                }
                let (duration_ms, wait_ms) = turn.timing();
                extra_events.push(Event::TurnFinished {
                    turn_id: turn.id.clone(),
                    ok: false,
                    interrupted: true,
                    error: None,
                    duration_ms,
                    wait_ms,
                    model: Some(turn.model_label.clone()),
                    provider: Some(turn.provider),
                    usage: None,
                    suppress_notify: false,
                    git_base_sha: None,
                    git_head_sha: None,
                });
            }
            if !state.queue.is_empty() {
                extra_events.push(Event::QueueUpdated {
                    queue: Vec::new(),
                    held: false,
                });
            }
            next.status = SessionStatus::Idle;
            next.process_alive = false;
            next.pending_summary = None;
            next.archived = true;
            next.pinned_at = None;
            next.unread = false;
            next.updated_at = now_ms();
            (next, extra_events)
        };
        let publish_result = match live
            .commit_archive(&self.engine, &next, extra_events, true)
            .await
        {
            Ok((committed, taken)) => {
                if let Some(driver) = taken.0 {
                    super::live::stop_driver_bounded(driver, super::live::STOP_DRIVER_TIMEOUT)
                        .await;
                }
                Ok(committed)
            }
            Err(err) => Err(err),
        };
        self.evict_idle_live_if_unshared(session_id, &live).await;
        publish_result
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
