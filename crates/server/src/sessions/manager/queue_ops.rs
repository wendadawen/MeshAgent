//! 排队消息原地编辑、搁置队列一键恢复与跨会话全文搜索门面。

use mesh_protocol::SessionSearchHit;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::{LiveSession, is_busy};
use crate::sessions::manager::SessionManager;
use crate::sessions::queue_state::QueueGate;
use crate::sessions::turn::settle_after_turn;

/// 广播当前队列状态（仅记录失败告警，不阻断主状态机推进）。
pub(in crate::sessions) async fn broadcast_queue_state(
    engine: &Engine,
    live: &LiveSession,
    session_id: &str,
    ctx: &str,
) {
    if let Err(err) = live.edit_queue(engine, |_| Ok(())).await {
        tracing::warn!(session_id, "{ctx}广播队列状态失败: {err}");
    }
}

/// 打断失败后将已提升到队首的排队消息回滚回原位置，失败时显式记录告警。
pub(in crate::sessions) async fn rollback_promoted_queue_item(
    engine: &Engine,
    live: &LiveSession,
    session_id: &str,
    qid: &str,
    orig_pos: usize,
) {
    let res = live
        .edit_queue(engine, |state| {
            if let Some(cur) = state.queue.iter().position(|item| item.id == qid)
                && cur != orig_pos
                && let Some(item) = state.queue.remove(cur)
            {
                let dest = orig_pos.min(state.queue.len());
                state.queue.insert(dest, item);
            }
            Ok(())
        })
        .await;
    if let Err(err) = res {
        tracing::warn!(session_id, "打断失败后回滚队列插队顺序失败: {err}");
    }
}

impl SessionManager {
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
        live.edit_queue(&self.engine, |state| {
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
            let Some(item) = state.queue.get_mut(pos) else {
                return Err(SessionError::NotFound(queue_id.to_owned()));
            };
            if trimmed.is_empty() && item.images.is_empty() {
                return Err(SessionError::InvalidInput("消息不能为空".into()));
            }
            item.text = trimmed.to_owned();
            Ok(())
        })
        .await
    }

    /// 恢复因打断或续跑失败而处于搁置态的排队队列：忙态打开闸门等待本轮收尾自动出队，空闲态立即出队启动。
    pub async fn resume_queue(&self, session_id: &str) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let (busy, is_top_level, has_work) = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            (
                is_busy(state.session.status),
                state.session.parent_id.is_none(),
                !state.queue.is_empty() || !state.system_queue.is_empty(),
            )
        };
        if has_work {
            self.clear_auto_continue_paused(session_id, is_top_level)
                .await?;
        }
        live.edit_queue(&self.engine, |state| {
            if state.gate == QueueGate::Held {
                state.gate = QueueGate::Open;
            }
            if let Some(turn) = state.current_turn.as_mut()
                && turn.interrupting
            {
                turn.queue_resumed_during_interrupt = true;
            }
            Ok(())
        })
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
}
