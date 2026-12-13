//! 驱动审批与提问事件处理：统一处理内置总控免审、待决入队、人工等待计时与事件广播。

use mesh_protocol::{
    ApprovalRequest, Event, QuestionItem, QuestionOption, QuestionRequest, SessionStatus,
};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::LiveSession;

pub(super) async fn on_approval(
    engine: &Engine,
    live: &LiveSession,
    approval_id: String,
    tool_name: String,
    summary: String,
    detail: Option<String>,
) -> Result<(), SessionError> {
    // 仅由装配层注入的精确白名单校验器决定是否免审放行内置总控工具，禁止子串模糊匹配与跨层硬编码。
    let auto_allow = {
        let checker = engine.auto_approve_tool.read().await.clone();
        if let Some(check) = checker {
            let session = live.inner.lock().await.session.clone();
            check(&session, &tool_name)
        } else {
            false
        }
    };
    if auto_allow {
        let driver = {
            let mut state = live.inner.lock().await;
            if state.turn_id.is_some() {
                state.turn_progressed = true;
            }
            state.driver.clone()
        };
        if let Some(driver) = driver {
            let _ = driver
                .respond_approval(&approval_id, mesh_protocol::ApprovalDecision::Allow)
                .await;
        }
        return Ok(());
    }
    let (session, request) = {
        let mut state = live.inner.lock().await;
        if state.turn_id.is_some() {
            state.turn_progressed = true;
        }
        let request = ApprovalRequest {
            id: approval_id,
            session_id: state.session.id.clone(),
            tool_name,
            summary,
            detail,
            created_at: now_ms(),
        };
        state.pending.push(request.clone());
        state.mark_wait_start();
        state.session.status = SessionStatus::WaitingApproval;
        state.session.updated_at = now_ms();
        (state.session.clone(), request)
    };
    engine::persist(engine, &session).await?;
    let session_id = session.id.clone();
    engine::publish(
        engine,
        Some(&session_id),
        Event::ApprovalRequested { request },
    )
    .await?;
    engine::publish_session(engine, &session).await
}

pub(super) async fn on_question(
    engine: &Engine,
    live: &LiveSession,
    question_id: String,
    prompt: String,
    options: Vec<QuestionOption>,
    items: Vec<QuestionItem>,
    deferred: bool,
) -> Result<(), SessionError> {
    let has_team_router = engine.extra_mcps.read().await.is_some();
    let (session, request) = {
        let mut state = live.inner.lock().await;
        if state.turn_id.is_some() {
            state.turn_progressed = true;
        }
        let awaiting_parent =
            has_team_router && state.dispatched && state.session.parent_id.is_some();
        let request = QuestionRequest {
            id: question_id,
            session_id: state.session.id.clone(),
            prompt,
            options,
            items,
            deferred,
            awaiting_parent,
            created_at: now_ms(),
        };
        state.pending_questions.push(request.clone());
        if !deferred {
            state.mark_wait_start();
            state.session.status = SessionStatus::WaitingApproval;
        }
        state.session.updated_at = now_ms();
        (state.session.clone(), request)
    };
    engine::persist(engine, &session).await?;
    let session_id = session.id.clone();
    engine::publish(
        engine,
        Some(&session_id),
        Event::QuestionRequested { request },
    )
    .await?;
    engine::publish_session(engine, &session).await
}
