//! 对话内协作网关分发：顶层最新页协作快照、停止全部、单独继续与按轮只读事件分页。

use mesh_protocol::{ErrorPayload, Reply, RpcResult};

use crate::gateway::AppState;

const DEFAULT_COLLAB_TURN_EVENTS_LIMIT: u32 = 200;
/// 严格小于会话层单页上限（500），保证 `page_limit + 1` 探针能准确计算 `has_more`。
const MAX_COLLAB_TURN_EVENTS_PAGE_LIMIT: u32 = 499;

pub(super) async fn get_session(
    state: &AppState,
    session_id: &str,
    before_seq: Option<u64>,
    limit: Option<u32>,
) -> RpcResult {
    let detail = match state
        .sessions
        .get_session_detail(session_id, before_seq, limit)
        .await
    {
        Ok(detail) => detail,
        Err(error) => return fail(error),
    };
    let collab = if before_seq.is_none() && detail.session.parent_id.is_none() {
        match state.sessions.list_collab_children(session_id).await {
            Ok(children) => children,
            Err(error) => return fail(error),
        }
    } else {
        Vec::new()
    };
    ok(Reply::SessionDetail {
        session: Box::new(detail.session),
        events: detail.events,
        has_more: detail.has_more,
        queue: detail.queue,
        pending_approvals: detail.pending_approvals,
        pending_questions: detail.pending_questions,
        stats: detail.stats,
        collab,
    })
}

pub(super) async fn interrupt_session_all(state: &AppState, session_id: &str) -> RpcResult {
    match state.sessions.interrupt_session_all(session_id).await {
        Ok(()) => ok(Reply::Ok),
        Err(error) => fail(error),
    }
}

pub(super) async fn detach_session(state: &AppState, session_id: &str) -> RpcResult {
    match state.sessions.detach_session(session_id).await {
        Ok(session) => ok(Reply::Session(Box::new(session))),
        Err(error) => fail(error),
    }
}

pub(super) async fn get_turn_events(
    state: &AppState,
    parent_id: &str,
    child_id: &str,
    turn_id: &str,
    after_seq: Option<u64>,
    limit: Option<u32>,
) -> RpcResult {
    let page_limit = limit
        .unwrap_or(DEFAULT_COLLAB_TURN_EVENTS_LIMIT)
        .clamp(1, MAX_COLLAB_TURN_EVENTS_PAGE_LIMIT);
    let mut events = match state
        .sessions
        .list_collab_turn_events(
            parent_id,
            child_id,
            turn_id,
            after_seq,
            page_limit.saturating_add(1),
        )
        .await
    {
        Ok(events) => events,
        Err(error) => return fail(error),
    };
    let has_more = events.len() > page_limit as usize;
    if has_more {
        events.truncate(page_limit as usize);
    }
    ok(Reply::CollabTurnEvents { events, has_more })
}

fn ok(reply: Reply) -> RpcResult {
    RpcResult::Ok(Box::new(reply))
}

fn fail(error: impl Into<ErrorPayload>) -> RpcResult {
    RpcResult::Err(error.into())
}
