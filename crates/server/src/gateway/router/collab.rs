//! 对话内协作网关分发：顶层最新页协作快照、停止全部与按轮只读事件分页。

use mesh_protocol::{Reply, RpcResult};

use super::{fail, ok};
use crate::gateway::AppState;

const DEFAULT_COLLAB_TURN_EVENTS_LIMIT: u32 = 200;
/// 严格小于会话层单页上限（500），保证 `page_limit + 1` 探针能准确计算 `has_more`。
const MAX_COLLAB_TURN_EVENTS_PAGE_LIMIT: u32 = 499;

pub(super) async fn list_pending(state: &AppState) -> RpcResult {
    let (approvals, questions) = state.sessions.list_pending().await;
    ok(Reply::Pending {
        approvals,
        questions,
    })
}

pub(super) async fn snapshot(state: &AppState, parent_id: &str) -> RpcResult {
    match state.sessions.list_collab_children(parent_id).await {
        Ok(collab) => ok(Reply::CollabSnapshot { collab }),
        Err(error) => fail(error),
    }
}

pub(super) async fn get_session_history(
    state: &AppState,
    session_id: &str,
    before_seq: u64,
    limit: Option<u32>,
) -> RpcResult {
    match state
        .sessions
        .get_session_history(session_id, before_seq, limit)
        .await
    {
        Ok((events, has_more)) => ok(Reply::SessionHistoryPage { events, has_more }),
        Err(error) => fail(error),
    }
}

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
    let mut session = detail.session;
    super::enrich_session(state, &mut session).await;
    ok(Reply::SessionDetail {
        session: Box::new(session),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::{
        auth::Principal,
        router,
        tests::{new_test_child, new_test_session, pair_link, test_app_state},
    };
    use mesh_protocol::{Command, ErrorCode};

    #[tokio::test]
    async fn lightweight_routes_are_authenticated_and_read_only() -> Result<(), String> {
        let (_dir, state) = test_app_state().await?;
        let (link, _) = pair_link(&state, "测试端").await;
        let principal = Principal { link_id: link.id };
        let parent = new_test_session(&state).await;
        let child = new_test_child(&state, &parent.id).await;
        let before = state
            .store
            .latest_seq()
            .await
            .map_err(|err| err.to_string())?;
        let call =
            |principal, cmd| router::dispatch(&state, uuid::Uuid::nil(), principal, "local", cmd);
        assert!(
            matches!(call(None,Command::ListPending).await,RpcResult::Err(e) if e.code==ErrorCode::Unauthorized)
        );
        assert!(
            matches!(call(Some(&principal),Command::ListPending).await,RpcResult::Ok(r) if matches!(*r,Reply::Pending{..}))
        );
        let snapshot = |id| Command::GetCollabSnapshot { parent_id: id };
        let result = call(Some(&principal), snapshot(parent.id)).await;
        assert!(
            matches!(result,RpcResult::Ok(r) if matches!(r.as_ref(),Reply::CollabSnapshot{collab} if collab.len()==1 && collab[0].child_id==child.id))
        );
        assert!(matches!(
            call(Some(&principal), snapshot(child.id)).await,
            RpcResult::Err(_)
        ));
        assert_eq!(
            before,
            state
                .store
                .latest_seq()
                .await
                .map_err(|err| err.to_string())?
        );
        Ok(())
    }
}
