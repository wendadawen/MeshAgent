//! 排队消息原地编辑、搁置队列一键恢复与跨会话全文搜索门面。

use std::collections::HashSet;

use mesh_protocol::{QueuedMessage, Session, SessionSearchHit, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::{LiveSession, is_busy};
use crate::sessions::manager::SessionManager;
use crate::sessions::queue_state::{
    QueueGate, check_message_text_bytes, check_queue_text_budget, queue_snapshot,
};
use crate::sessions::turn::settle_after_turn;

/// 打断失败后将已提升到队首的排队消息回滚回原位置，失败时显式记录告警。
pub(in crate::sessions) async fn rollback_promoted_queue_item(
    engine: &Engine,
    live: &LiveSession,
    session_id: &str,
    qid: &str,
    orig_pos: usize,
) {
    let res = live
        .commit_queue_edit(
            engine,
            |state| {
                let mut queue = queue_snapshot(&state.queue);
                let move_to = state
                    .queue
                    .iter()
                    .position(|item| item.id == qid)
                    .filter(|&cur| cur != orig_pos)
                    .map(|cur| (cur, orig_pos.min(state.queue.len().saturating_sub(1))));
                if let Some((cur, dest)) = move_to {
                    let item = queue.remove(cur);
                    queue.insert(dest, item);
                }
                Ok((queue, state.is_queue_held(), move_to))
            },
            |state, move_to| {
                if let Some((cur, dest)) = move_to
                    && let Some(item) = state.queue.remove(cur)
                {
                    let clamped = dest.min(state.queue.len());
                    state.queue.insert(clamped, item);
                }
            },
        )
        .await;
    if let Err(err) = res {
        tracing::warn!(session_id, "打断失败后回滚队列插队顺序失败: {err}");
    }
}

impl SessionManager {
    /// 取消排队中尚未发送的消息（写库成功后再移除内存队列与清理关联异步提问占位）。
    pub async fn cancel_queued_message(
        &self,
        session_id: &str,
        queue_id: &str,
    ) -> Result<QueuedMessage, SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        live.commit_queue_edit(
            &self.engine,
            |state| {
                let not_found = || SessionError::NotFound(queue_id.to_owned());
                let pos = state
                    .queue
                    .iter()
                    .position(|item| item.id == queue_id)
                    .ok_or_else(not_found)?;
                if state.gate == QueueGate::Promoting && pos == 0 {
                    return Err(not_found());
                }
                let mut queue = queue_snapshot(&state.queue);
                queue.remove(pos);
                let held = state.gate == QueueGate::Held && !queue.is_empty();
                Ok((queue, held, ()))
            },
            |state, ()| {
                let removed = state.take_queued(queue_id);
                if removed.is_ok() {
                    state.clear_deferred_answer_owner(queue_id);
                    if state.queue.is_empty() && state.gate == QueueGate::Held {
                        state.gate = QueueGate::Open;
                    }
                }
                removed
            },
        )
        .await?
    }

    /// 原地修改排队中尚未发送的消息正文（不改变原排队位置与已附加图片；已提升队首不可改）。
    pub async fn update_queued_message(
        &self,
        session_id: &str,
        queue_id: &str,
        text: &str,
    ) -> Result<(), SessionError> {
        let trimmed = text.trim();
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        live.commit_queue_edit(
            &self.engine,
            |state| {
                if state.session.archived {
                    return Err(SessionError::Archived);
                }
                let pos = state
                    .queue
                    .iter()
                    .position(|item| item.id == queue_id)
                    .ok_or_else(|| SessionError::NotFound(queue_id.to_owned()))?;
                if state.gate == QueueGate::Promoting && pos == 0 {
                    return Err(SessionError::NotFound(queue_id.to_owned()));
                }
                let Some(item) = state.queue.get(pos) else {
                    return Err(SessionError::NotFound(queue_id.to_owned()));
                };
                if trimmed.is_empty() && item.images.is_empty() {
                    return Err(SessionError::InvalidInput("消息不能为空".into()));
                }
                check_message_text_bytes(trimmed)?;
                check_queue_text_budget(&state.queue, item.text.len(), trimmed.len())?;
                let mut queue = queue_snapshot(&state.queue);
                if let Some(preview) = queue.get_mut(pos) {
                    preview.text = trimmed.to_owned();
                }
                Ok((queue, state.is_queue_held(), ()))
            },
            |state, ()| {
                if let Some(item) = state.queue.iter_mut().find(|item| item.id == queue_id) {
                    item.text = trimmed.to_owned();
                }
            },
        )
        .await
    }

    /// 恢复因打断或续跑失败而处于搁置态的排队队列：忙态打开闸门等待本轮收尾自动出队，空闲态立即出队启动。
    pub async fn resume_queue(&self, session_id: &str) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let waiting = {
            let state = live.inner.lock().await;
            state
                .waiting_resume()
                .then(|| state.turn_id().map(str::to_owned))
                .flatten()
        };
        if let Some(turn_id) = waiting {
            crate::sessions::resume::resume_locked(&self.engine, &live, &turn_id).await?;
            if !live.inner.lock().await.is_queue_held() {
                return Ok(());
            }
        }
        let (busy, is_top_level, has_work) = {
            let mut state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if !is_busy(state.session.status) {
                state.consecutive_failures = 0;
            }
            (
                is_busy(state.session.status),
                state.session.parent_id.is_none(),
                !state.queue.is_empty(),
            )
        };
        if has_work {
            self.clear_auto_continue_paused(session_id, is_top_level)
                .await?;
        }
        live.commit_queue_edit(
            &self.engine,
            |state| Ok((queue_snapshot(&state.queue), false, ())),
            |state, ()| {
                state.open_gate_for_resume();
                if !busy && state.session.status == SessionStatus::Error {
                    state.session.status = SessionStatus::Idle;
                }
            },
        )
        .await?;
        if !busy && has_work {
            settle_after_turn(&self.engine, &live).await?;
        }
        Ok(())
    }

    /// 基于 Hub SQLite FTS5 执行跨会话全文搜索（仅顶层会话，按相关性与活跃度返回）。
    pub async fn search_sessions(
        &self,
        query: &str,
        include_archived: bool,
        limit: Option<u32>,
    ) -> Result<Vec<SessionSearchHit>, SessionError> {
        self.engine
            .store
            .search_sessions(query, include_archived, limit)
            .await
            .map_err(engine::map_store)
    }

    /// 按给定顺序重排当前所有未归档顶层置顶会话，通过递减 `pinned_at` 持久化并跨端广播。
    pub async fn reorder_pinned_sessions(
        &self,
        session_ids: &[String],
    ) -> Result<Vec<Session>, SessionError> {
        let _reorder_guard = self.reorder_pin_lock.lock().await;
        let mut current = self
            .engine
            .store
            .list_sessions(false)
            .await
            .map_err(|e| SessionError::Storage(e.to_string()))?;
        self.overlay_live_sessions(&mut current).await;
        current.retain(|s| s.parent_id.is_none() && !s.archived && s.pinned_at.is_some());
        current.sort_by(|a, b| b.pinned_at.cmp(&a.pinned_at).then_with(|| a.id.cmp(&b.id)));
        let pinned_set: HashSet<&str> = current.iter().map(|s| s.id.as_str()).collect();
        let mut ordered = Vec::with_capacity(current.len());
        let mut seen = HashSet::with_capacity(current.len());
        for id in session_ids {
            if pinned_set.contains(id.as_str()) && seen.insert(id.clone()) {
                ordered.push(id.clone());
            }
        }
        for s in &current {
            if seen.insert(s.id.clone()) {
                ordered.push(s.id.clone());
            }
        }
        let max_existing = current
            .iter()
            .filter_map(|s| s.pinned_at)
            .max()
            .unwrap_or(0);
        let top = crate::util::now_ms()
            .max(max_existing)
            .max(ordered.len() as i64);
        let mut lives = Vec::with_capacity(ordered.len());
        for id in &ordered {
            lives.push(self.live_for(id).await?);
        }
        // 仅占提交锁，按固定顺序获取，不等待多个会话的驱动操作锁。
        let mut order: Vec<_> = (0..lives.len()).collect();
        order.sort_unstable_by_key(|i| &lives[*i].id);
        let mut gates = Vec::with_capacity(order.len());
        for i in order {
            gates.push((i, lives[i].persist_gate.lock().await));
        }
        let _publish = self.engine.publish_lock.lock().await;
        let mut states = Vec::new();
        let mut updated = Vec::new();
        for (idx, live) in lives.iter().enumerate() {
            let state = live.inner.lock().await;
            let mut next = state.session.clone();
            if next.archived || next.parent_id.is_some() || next.pinned_at.is_none() {
                return Err(SessionError::Busy);
            }
            next.pinned_at = Some(top - idx as i64);
            updated.push(next);
            states.push(state);
        }
        self.engine.enrich_sessions(&mut updated).await;
        let changed: Vec<_> = updated
            .iter()
            .zip(&states)
            .filter_map(|(s, state)| (state.session.pinned_at != s.pinned_at).then_some(s))
            .collect();
        let events = self
            .engine
            .store
            .save_pins(&changed)
            .await
            .map_err(engine::map_store)?;
        for (i, mut gate) in gates {
            if states[i].session.pinned_at != updated[i].pinned_at {
                states[i].session.pinned_at = updated[i].pinned_at;
                *gate = states[i].advance_rev();
            }
        }
        drop(states);
        for event in events {
            let _ = self.engine.events.send(event);
        }
        Ok(updated)
    }
}
