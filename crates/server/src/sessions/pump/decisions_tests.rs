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
    use crate::sessions::queue_state::QueueGate;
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
            send_key: None,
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
        super::super::run_pump(rx, manager.engine.clone(), live.clone(), generation, None),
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

#[tokio::test]
async fn approval_and_blocking_question_without_active_turn_are_ignored() -> TestResult {
    let (hub, live) = harness().await?;
    let engine = &hub.manager.engine;

    on_approval(
        engine,
        &live,
        "ap-orphan".into(),
        "Shell".into(),
        "孤立审批".into(),
        None,
    )
    .await?;
    on_question(engine, &live, "q-orphan".into(), vec![], false).await?;
    {
        let state = live.inner.lock().await;
        assert!(state.pending.is_empty());
        assert!(state.pending_questions.is_empty());
        assert_eq!(state.session.status, SessionStatus::Idle);
    }

    // 异步提问（deferred: true）不切忙态，无活跃回合仍正常接受。
    on_question(engine, &live, "q-def".into(), vec![], true).await?;
    let state = live.inner.lock().await;
    assert_eq!(state.pending_questions.len(), 1);
    assert!(state.pending_questions[0].deferred);
    assert_eq!(state.session.status, SessionStatus::Idle);
    Ok(())
}

#[tokio::test]
async fn driver_closed_while_busy_without_active_turn_recovers_to_error_and_clears_pending()
-> TestResult {
    let (hub, live) = harness().await?;
    let manager = &hub.manager;
    let mut events = manager.subscribe();
    let generation = {
        let mut state = live.inner.lock().await;
        state.session.status = SessionStatus::WaitingApproval;
        state.session.process_alive = true;
        state.pending.push(ApprovalRequest {
            id: "ap-stale".into(),
            session_id: live.id.clone(),
            tool_name: "Shell".into(),
            summary: "残留审批".into(),
            detail: None,
            created_at: 1,
        });
        state.pending_questions.push(QuestionRequest {
            id: "q-stale".into(),
            session_id: live.id.clone(),
            items: vec![],
            deferred: false,
            awaiting_parent: false,
            created_at: 1,
        });
        sync_pending_summary(&mut state);
        state.driver_gen
    };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    drop(tx);
    super::super::run_pump(rx, manager.engine.clone(), live.clone(), generation, None).await;

    let state = live.inner.lock().await;
    assert_eq!(state.session.status, SessionStatus::Error);
    assert!(!state.session.process_alive);
    assert!(state.pending.is_empty());
    assert!(state.pending_questions.is_empty());
    assert!(state.session.pending_summary.is_none());
    drop(state);

    let mut saw_error = false;
    while let Ok(env) = events.try_recv() {
        if matches!(
            &env.event,
            Event::SessionUpdated { session }
                if session.status == SessionStatus::Error && session.pending_summary.is_none()
        ) {
            saw_error = true;
        }
    }
    assert!(saw_error, "无活跃回合忙态兜底必须持久化广播 Error 快照");
    Ok(())
}

#[tokio::test]
async fn auto_approval_failure_during_interrupt_or_stale_keeps_driver_alive() -> TestResult {
    use mesh_providers::{DriverEvent, DriverProcessStatus, DriverSession, ProviderError};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StubDriver {
        err_msg: &'static str,
        stops: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl DriverSession for StubDriver {
        async fn warm_up(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn send_turn(&self, _: mesh_providers::TurnInput) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn steer(&self, _: &mesh_providers::TurnInput) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn interrupt(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn compact(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn respond_approval(
            &self,
            _: &str,
            _: mesh_protocol::ApprovalDecision,
        ) -> Result<(), ProviderError> {
            Err(ProviderError::Process(self.err_msg.into()))
        }
        async fn respond_question(
            &self,
            _: &str,
            _: &[mesh_protocol::QuestionAnswer],
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn set_model(
            &self,
            _: &str,
            _: Option<&str>,
            _: bool,
            _: bool,
            _: Option<&str>,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn set_permission(
            &self,
            _: mesh_protocol::PermissionMode,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn process_status(&self) -> DriverProcessStatus {
            DriverProcessStatus {
                alive: true,
                pid: None,
            }
        }
        async fn stop(&self) -> Result<(), ProviderError> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    for (interrupting, err_msg, want_ok, want_interrupted) in [
        (true, "broken pipe on cancelled turn", false, true),
        (false, "未找到待处理的审批请求", true, false),
    ] {
        let (hub, live) = harness().await?;
        let manager = &hub.manager;
        let stops = Arc::new(AtomicUsize::new(0));
        let generation = {
            let mut state = live.inner.lock().await;
            state.begin_test_turn("t-auto");
            if let Some(turn) = state.current_turn.as_mut() {
                turn.interrupting = interrupting;
            }
            state.session.status = SessionStatus::Running;
            state.driver = Some(Arc::new(StubDriver {
                err_msg,
                stops: Arc::clone(&stops),
            }));
            state.driver_gen
        };
        *manager.engine.auto_approve_tool.write().await = Some(Arc::new(|_, _| true));
        let mut events = manager.subscribe();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(DriverEvent::ApprovalRequested {
            approval_id: "ap-auto".into(),
            tool_name: "mesh_team_list_models".into(),
            summary: String::new(),
            detail: None,
        })?;
        tx.send(DriverEvent::TurnFinished {
            ok: want_ok,
            interrupted: want_interrupted,
            error: None,
            usage: None,
        })?;
        let pump_task = tokio::spawn(super::super::run_pump(
            rx,
            manager.engine.clone(),
            live.clone(),
            generation,
            None,
        ));
        let finish = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let env = events.recv().await?;
                if let Event::TurnFinished {
                    ok, interrupted, ..
                } = env.event
                {
                    return Ok::<_, tokio::sync::broadcast::error::RecvError>((ok, interrupted));
                }
            }
        })
        .await??;
        assert_eq!(finish, (want_ok, want_interrupted));
        assert_eq!(stops.load(Ordering::SeqCst), 0);
        {
            let state = live.inner.lock().await;
            assert_eq!(state.session.status, SessionStatus::Idle);
            assert!(state.driver.is_some());
        }
        drop(tx);
        pump_task.await?;
        assert_eq!(stops.load(Ordering::SeqCst), 0);
    }
    Ok(())
}
