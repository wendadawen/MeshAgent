//! 会话辅助 RPC 路由（聚焦态、全文搜索、队列编辑与恢复），避免污染网页路由边界。

use std::sync::Arc;

use mesh_protocol::{Command, ErrorPayload, Reply};

use crate::gateway::AppState;
use crate::gateway::idempotency::run_detached;

/// 分发会话辅助指令；非本模块负责的指令原样返还，交由后续路由继续匹配。
pub(super) async fn try_dispatch(
    state: &Arc<AppState>,
    conn_id: uuid::Uuid,
    command: Command,
) -> Result<Result<Reply, Command>, ErrorPayload> {
    match command {
        Command::SetFocus {
            session_id,
            active,
            desktop,
            stream,
        } => {
            state
                .focus
                .set(conn_id, session_id, active, desktop, stream);
            Ok(Ok(Reply::Ok))
        }
        Command::SearchSessions {
            query,
            include_archived,
            limit,
        } => {
            let hits = state
                .sessions
                .search_sessions(&query, include_archived, limit)
                .await?;
            Ok(Ok(Reply::SearchSessions { hits }))
        }
        Command::UpdateQueuedMessage {
            session_id,
            queue_id,
            text,
        } => Ok(Ok(run_detached(state, |s| async move {
            s.sessions
                .update_queued_message(&session_id, &queue_id, &text)
                .await?;
            Ok(Reply::Ok)
        })
        .await?)),
        Command::ResumeQueue { session_id } => Ok(Ok(run_detached(state, |s| async move {
            s.sessions.resume_queue(&session_id).await?;
            Ok(Reply::Ok)
        })
        .await?)),
        other => Ok(Err(other)),
    }
}
