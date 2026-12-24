//! 驱动审批与提问事件处理：统一处理内置总控免审、待决入队、人工等待计时与事件广播。

use mesh_protocol::{ApprovalRequest, Event, QuestionItem, QuestionRequest, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine::{Engine, now_ms};
use crate::sessions::live::{LiveSession, LiveState, provider_err};

/// 根据当前挂起审批/提问刷新会话的一句话待处理摘要（纯运行态，不落盘）。
pub(in crate::sessions) fn sync_pending_summary(state: &mut LiveState) {
    state.session.pending_summary =
        compute_pending_summary(&state.pending, &state.pending_questions);
}

pub(in crate::sessions) fn compute_pending_summary(
    pending: &[ApprovalRequest],
    questions: &[QuestionRequest],
) -> Option<String> {
    if let Some(req) = pending.first() {
        let tool = req.tool_name.trim();
        let detail = compact_line(&req.summary, 64);
        let text = match (tool.is_empty(), detail.is_empty()) {
            (false, false) => format!("{tool} · {detail}"),
            (false, true) => tool.to_owned(),
            (true, false) => detail,
            (true, true) => "等待确认".to_owned(),
        };
        return Some(text);
    }
    let q = questions.iter().find(|item| !item.awaiting_parent)?;
    let line = compact_line(&q.summary(), 72);
    Some(if line.is_empty() {
        "等待回答".to_owned()
    } else {
        line
    })
}

fn compact_line(raw: &str, max_chars: usize) -> String {
    let joined = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = joined.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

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
        let driver = live
            .inner
            .lock()
            .await
            .driver
            .clone()
            .ok_or_else(|| SessionError::Provider("自动审批时驱动未就绪".into()))?;
        // 无法确定响应是否已被底层消费，不盲目重试或重复提交人工审批。
        return driver
            .respond_approval(&approval_id, mesh_protocol::ApprovalDecision::Allow)
            .await
            .map_err(provider_err);
    }
    let ((rev, session), request) = {
        let mut state = live.inner.lock().await;
        let mut request = ApprovalRequest {
            id: approval_id,
            session_id: state.session.id.clone(),
            tool_name,
            summary,
            detail,
            created_at: now_ms(),
        };
        if let Some(old) = state.pending.iter_mut().find(|old| old.id == request.id) {
            request.created_at = old.created_at;
            if *old == request {
                return Ok(());
            }
            old.clone_from(&request);
        } else {
            state.pending.push(request.clone());
        }
        state.mark_wait_start();
        state.session.status = SessionStatus::WaitingApproval;
        sync_pending_summary(&mut state);
        state.session.updated_at = now_ms();
        (state.snapshot(), request)
    };
    live.persist_snapshot(
        engine,
        rev,
        &session,
        Some(Event::ApprovalRequested { request }),
    )
    .await
}

pub(super) async fn on_question(
    engine: &Engine,
    live: &LiveSession,
    question_id: String,
    items: Vec<QuestionItem>,
    deferred: bool,
) -> Result<(), SessionError> {
    let has_team_router = engine.extra_mcps.read().await.is_some();
    let ((rev, session), request) = {
        let mut state = live.inner.lock().await;
        let awaiting_parent =
            has_team_router && state.dispatched() && state.session.parent_id.is_some();
        let mut request = QuestionRequest {
            id: question_id,
            session_id: state.session.id.clone(),
            items,
            deferred,
            awaiting_parent,
            created_at: now_ms(),
        };
        if let Some(old) = state
            .pending_questions
            .iter_mut()
            .find(|old| old.id == request.id)
        {
            // 同 ID 刷新仅更新问题内容，保留首次等待方式与已上报状态。
            request.created_at = old.created_at;
            request.awaiting_parent = old.awaiting_parent;
            request.deferred = old.deferred;
            if *old == request {
                return Ok(());
            }
            old.clone_from(&request);
        } else {
            state.pending_questions.push(request.clone());
        }
        if !request.deferred {
            state.mark_wait_start();
            state.session.status = SessionStatus::WaitingApproval;
        }
        sync_pending_summary(&mut state);
        state.session.updated_at = now_ms();
        (state.snapshot(), request)
    };
    live.persist_snapshot(
        engine,
        rev,
        &session,
        Some(Event::QuestionRequested { request }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::test_support::{TestHub, TestResult};
    use mesh_protocol::ProviderKind;
    use std::sync::Arc;

    async fn harness() -> TestResult<(TestHub, Arc<LiveSession>)> {
        let hub = TestHub::with_mock("pump").await?;
        let s = hub
            .create_session(ProviderKind::Mock, None, None, None)
            .await?;
        let live = hub.manager.live_for(&s.id).await?;
        Ok((hub, live))
    }

    #[tokio::test]
    async fn repeated_requests_are_idempotent_and_auto_approval_requires_a_driver() -> TestResult {
        let (hub, live) = harness().await?;
        let engine = &hub.manager.engine;
        live.inner.lock().await.begin_test_turn("t");
        for summary in ["原始", "新参数", "新参数"] {
            on_approval(
                engine,
                &live,
                "a".into(),
                "Read".into(),
                summary.into(),
                None,
            )
            .await?;
            on_question(engine, &live, "q".into(), vec![], false).await?;
        }
        {
            let state = live.inner.lock().await;
            assert_eq!(state.pending.len(), 1);
            assert_eq!(state.pending[0].summary, "新参数");
            assert_eq!(state.pending_questions.len(), 1);
            assert_eq!(state.session.status, SessionStatus::WaitingApproval);
        }
        *engine.auto_approve_tool.write().await = Some(Arc::new(|_, _| true));
        assert!(matches!(
            on_approval(
                engine,
                &live,
                "auto".into(),
                "Read".into(),
                String::new(),
                None
            )
            .await,
            Err(SessionError::Provider(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn failed_driver_event_ends_turn_once_and_parks_queued_work() -> TestResult {
        use crate::sessions::{pump::run_pump, queue_state::QueueGate};
        use mesh_protocol::QueuedMessage;
        use mesh_providers::DriverEvent;
        let (hub, live) = harness().await?;
        let manager = &hub.manager;
        let generation = {
            let mut state = live.inner.lock().await;
            state.begin_test_turn("t");
            state.queue.push_back(QueuedMessage {
                id: "queued".into(),
                text: "续跑".into(),
                images: vec![],
                queued_at: 1,
            });
            state.driver_gen
        };
        *manager.engine.auto_approve_tool.write().await = Some(Arc::new(|_, _| true));
        let mut events = manager.subscribe();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(DriverEvent::ApprovalRequested {
            approval_id: "auto".into(),
            tool_name: "Read".into(),
            summary: String::new(),
            detail: None,
        })?;
        tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        })?;
        drop(tx);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run_pump(rx, manager.engine.clone(), live.clone(), generation, None),
        )
        .await?;
        let mut finishes = vec![];
        while let Ok(env) = events.try_recv() {
            if let Event::TurnFinished { ok, .. } = env.event {
                finishes.push(ok);
            }
        }
        assert_eq!(finishes, [false]);
        let state = live.inner.lock().await;
        assert_eq!(state.session.status, SessionStatus::Error);
        assert_eq!(state.gate, QueueGate::Held);
        assert_eq!(state.queue.len(), 1);
        Ok(())
    }
}
