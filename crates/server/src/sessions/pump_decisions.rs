//! 驱动审批与提问事件处理：统一处理内置总控免审、待决入队、人工等待计时与事件广播。

use mesh_protocol::{ApprovalRequest, Event, QuestionItem, QuestionRequest, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine::{Engine, now_ms};
use crate::sessions::live::{LiveSession, provider_err};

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
    use crate::sessions::{CreateSessionParams, SessionManager};
    use crate::storage::SqliteStore;
    use mesh_protocol::ProviderKind;
    use mesh_providers::{MockDriver, ProviderRegistry};
    use std::sync::Arc;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    async fn harness() -> TestResult<(SessionManager, Arc<LiveSession>)> {
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(MockDriver::new()));
        let manager = SessionManager::new(
            Arc::new(SqliteStore::open_in_memory().await?),
            Arc::new(providers),
            Default::default(),
        );
        let s = manager
            .create_session(CreateSessionParams {
                provider: ProviderKind::Mock,
                model: None,
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: None,
                title: None,
                permission: None,
            })
            .await?;
        let live = manager.live_for(&s.id).await?;
        Ok((manager, live))
    }

    #[tokio::test]
    async fn repeated_requests_are_idempotent_and_auto_approval_requires_a_driver() -> TestResult {
        let (manager, live) = harness().await?;
        let engine = &manager.engine;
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
        let (manager, live) = harness().await?;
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
            run_pump(
                rx,
                Vec::new(),
                manager.engine.clone(),
                live.clone(),
                generation,
            ),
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
