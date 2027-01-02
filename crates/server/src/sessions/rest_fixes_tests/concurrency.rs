//! `sessions` 剩余缺陷回归测试（二）：泵 EOF/免审守卫、序号上界、自动压缩、交接游标、并发槽位、防重答、有界停驱与大图首页。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mesh_protocol::{
    CollabTurnStatus, ContextResetKind, Event, ImageAttachment, PermissionMode, ProviderKind,
    QuestionRequest, SessionStatus, TurnKind, TurnUsage,
};
use mesh_providers::{DriverEvent, SessionDriver};
use uuid::Uuid;

use super::create_params;
use crate::sessions::live::stop_driver_bounded;
use crate::sessions::manager::SwitchAgentParams;
use crate::sessions::test_support::events::wait_event;
use crate::sessions::test_support::fake_driver::{FakeDriver, FakeDriverConfig};
use crate::sessions::test_support::{TestHub, TestResult, mock_delegation_map};
use crate::sessions::{CreateChildParams, SessionError};

#[tokio::test]
async fn driver_eof_after_interrupt_finishes_as_interrupted_without_agent_exited() -> TestResult {
    let hub = TestHub::with_mock("eof-interrupt").await?;
    let m = &hub.manager;
    let s = m
        .create_session(create_params(ProviderKind::Mock, Some("EOF打断")))
        .await?;
    let live = m.live_for(&s.id).await?;
    let generation = {
        let mut st = live.inner.lock().await;
        st.begin_test_turn("t-int");
        if let Some(turn) = st.current_turn.as_mut() {
            turn.interrupting = true;
        }
        st.session.status = SessionStatus::Running;
        st.session.process_alive = true;
        st.driver_gen
    };
    let mut rx = m.subscribe();
    let (tx, rx_driver) = tokio::sync::mpsc::unbounded_channel::<DriverEvent>();
    drop(tx);
    crate::sessions::pump::run_pump(
        rx_driver,
        m.engine.clone(),
        Arc::clone(&live),
        generation,
        None,
    )
    .await;
    let fin = wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(s.id.as_str())
            && matches!(e.event, Event::TurnFinished { .. })
    })
    .await?;
    assert!(matches!(
        fin.event,
        Event::TurnFinished {
            ok: false,
            interrupted: true,
            error: None,
            ..
        }
    ));
    assert_eq!(live.inner.lock().await.consecutive_failures, 0);
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn orphaned_auto_approval_while_idle_is_ignored_without_killing_driver() -> TestResult {
    let hub = TestHub::with_mock("orphan-auto-ap").await?;
    let m = &hub.manager;
    let s = m
        .create_session(create_params(ProviderKind::Mock, Some("免审孤儿")))
        .await?;
    let live = m.live_for(&s.id).await?;
    *m.engine.auto_approve_tool.write().await = Some(Arc::new(|_, _| true));
    let (tx, rx_driver) = tokio::sync::mpsc::unbounded_channel();
    tx.send(DriverEvent::ApprovalRequested {
        approval_id: "ap-idle".into(),
        tool_name: "mesh_team_list_models".into(),
        summary: "孤儿".into(),
        detail: None,
    })?;
    drop(tx);
    let generation = live.inner.lock().await.driver_gen;
    crate::sessions::pump::run_pump(
        rx_driver,
        m.engine.clone(),
        Arc::clone(&live),
        generation,
        None,
    )
    .await;
    assert_eq!(live.inner.lock().await.session.status, SessionStatus::Idle);
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn max_seq_bounds_in_history_and_collab_events_do_not_error() -> TestResult {
    let hub = TestHub::with_mock("seq-bounds").await?;
    let m = &hub.manager;
    let parent = m
        .create_session(create_params(ProviderKind::Mock, Some("父")))
        .await?;
    let child = m
        .create_child_session(CreateChildParams {
            id: Uuid::new_v4().to_string(),
            parent_id: parent.id.clone(),
            title: "子".into(),
            provider: ProviderKind::Mock,
            model: "fake-model".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            permission: PermissionMode::Ask,
        })
        .await?;
    let (history, _) = m
        .get_session_history(&parent.id, u64::MAX, Some(50))
        .await?;
    assert!(history.len() <= 50);

    let tid = Uuid::new_v4().to_string();
    hub.store
        .upsert_collab_turn(&mesh_protocol::CollabTurn {
            turn_id: tid.clone(),
            parent_id: parent.id.clone(),
            child_id: child.id.clone(),
            round: 1,
            status: CollabTurnStatus::Running,
            start_seq: Some(1),
            end_seq: None,
            error: None,
            handled_at: None,
            created_at: 1,
            finished_at: None,
        })
        .await?;
    let evs = m
        .list_collab_turn_events(&parent.id, &child.id, &tid, Some(i64::MAX as u64), 10)
        .await?
        .0;
    assert!(evs.is_empty());
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn auto_compacted_clears_stale_context_used_watermark() -> TestResult {
    let hub = TestHub::with_mock("auto-compact-wm").await?;
    let m = &hub.manager;
    let s = m
        .create_session(create_params(ProviderKind::Mock, Some("水位")))
        .await?;
    let live = m.live_for(&s.id).await?;
    {
        let mut st = live.inner.lock().await;
        st.session.context_used = Some(900_000);
        st.session.context_limit = 1_000_000;
    }
    crate::sessions::telemetry::on_context(
        &m.engine,
        &live,
        None,
        None,
        Some(ContextResetKind::Compact),
    )
    .await?;
    assert_eq!(live.inner.lock().await.session.context_used, None);
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn switch_away_after_failed_first_turn_preserves_handoff_context() -> TestResult {
    let fail_claude = Arc::new(AtomicBool::new(true));
    let fail_flag = Arc::clone(&fail_claude);
    let log = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let mock_drv = FakeDriver::from_config(FakeDriverConfig {
        log: Arc::clone(&log),
        ..FakeDriverConfig::new(ProviderKind::Mock)
    });
    let claude_drv = FakeDriver::from_config(FakeDriverConfig {
        log: Arc::clone(&log),
        turn_hook: Some(Arc::new(move |ctx| {
            if fail_flag.load(Ordering::SeqCst) {
                return Err(mesh_providers::ProviderError::Unavailable(
                    "暂不可用".into(),
                ));
            }
            ctx.emit(DriverEvent::TextDelta { text: "ok".into() });
            ctx.finish(true);
            Ok(true)
        })),
        ..FakeDriverConfig::new(ProviderKind::Claude)
    });
    let hub = TestHub::with_drivers(
        "switch-fail-handoff",
        vec![
            Arc::new(mock_drv) as Arc<dyn SessionDriver>,
            Arc::new(claude_drv) as Arc<dyn SessionDriver>,
        ],
    )
    .await?;
    let m = &hub.manager;
    let mut rx = m.subscribe();
    let s = m
        .create_session(create_params(ProviderKind::Mock, Some("切换交接")))
        .await?;
    m.send_message(&s.id, "FIRST-MOCK-FACT", Vec::new(), false)
        .await?;
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let sw = |provider| SwitchAgentParams {
        session_id: s.id.clone(),
        provider,
        model: None,
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
    };
    m.switch_session_agent(sw(ProviderKind::Claude)).await?;
    let _ = m
        .send_message(&s.id, "CLAUDE-FAIL-REQ", Vec::new(), false)
        .await;
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::TurnFinished { ok: false, .. })
    })
    .await?;
    m.switch_session_agent(sw(ProviderKind::Mock)).await?;
    m.switch_session_agent(sw(ProviderKind::Claude)).await?;
    fail_claude.store(false, Ordering::SeqCst);
    m.send_message(&s.id, "CLAUDE-RETRY", Vec::new(), false)
        .await?;
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let sent = log.lock().await;
    let last = sent.last().map(String::as_str).unwrap_or_default();
    assert!(
        last.contains("FIRST-MOCK-FACT"),
        "首轮失败后切走切回不得丢失交接上下文: {last}"
    );
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn concurrent_dispatch_enforces_max_running_children() -> TestResult {
    let drv = Arc::new(FakeDriver::from_config(FakeDriverConfig {
        turn_hook: Some(Arc::new(|ctx| {
            ctx.emit(DriverEvent::ApprovalRequested {
                approval_id: format!("ap-{}", Uuid::new_v4()),
                tool_name: "shell".into(),
                summary: "hold".into(),
                detail: None,
            });
            Ok(true)
        })),
        ..FakeDriverConfig::new(ProviderKind::Mock)
    }));
    let hub = TestHub::with_drivers("slot-cap", vec![drv]).await?;
    let m = &hub.manager;
    m.set_delegated_models(mock_delegation_map(&["fake-model"]))
        .await;
    assert_eq!(
        m.max_running_children(),
        mesh_protocol::DEFAULT_MAX_RUNNING_CHILDREN as usize,
        "默认并发子会话上限应为 32"
    );
    // 动态下调上限为 16 后，并发派工 20 个必须精确放行 16 个并拦截多余 4 个。
    m.set_max_running_children(16);
    let parent = m
        .create_session(create_params(ProviderKind::Mock, Some("父")))
        .await?;
    let mut children = Vec::new();
    for i in 0..20 {
        let c = m
            .create_child_session(CreateChildParams {
                id: Uuid::new_v4().to_string(),
                parent_id: parent.id.clone(),
                title: format!("c{i}"),
                provider: ProviderKind::Mock,
                model: "fake-model".into(),
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: None,
                permission: PermissionMode::Ask,
            })
            .await?;
        children.push(c.id);
    }
    let mut set = tokio::task::JoinSet::new();
    for cid in &children {
        let mgr = Arc::clone(m);
        let pid = parent.id.clone();
        let cid = cid.clone();
        set.spawn(async move {
            mgr.dispatch_collab_turn(&pid, &cid, Uuid::new_v4(), "ask")
                .await
        });
    }
    let mut ok_count = 0usize;
    let mut err_count = 0usize;
    while let Some(res) = set.join_next().await {
        match res? {
            Ok(_) => ok_count += 1,
            Err(_) => err_count += 1,
        }
    }
    assert_eq!(
        ok_count, 16,
        "并发派工必须精确放行 16 个并拦截多余 4 个: ok={ok_count}, err={err_count}"
    );
    assert_eq!(err_count, 4);
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn duplicate_deferred_answer_submission_is_rejected_while_in_flight() -> TestResult {
    let hub = TestHub::with_mock("dup-deferred").await?;
    let m = &hub.manager;
    let s = m
        .create_session(create_params(ProviderKind::Mock, Some("防重答")))
        .await?;
    let live = m.live_for(&s.id).await?;
    {
        let mut st = live.inner.lock().await;
        st.session.status = SessionStatus::Running;
        st.pending_questions.push(QuestionRequest {
            id: "q-dup".into(),
            session_id: s.id.clone(),
            items: Vec::new(),
            deferred: true,
            awaiting_parent: false,
            created_at: 1,
        });
    }
    m.respond_question(&s.id, "q-dup", "first-answer").await?;
    assert!(matches!(
        m.respond_question(&s.id, "q-dup", "second-answer").await,
        Err(SessionError::Busy)
    ));
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn stop_driver_bounded_returns_when_driver_hangs() -> TestResult {
    struct HungDriver;

    #[async_trait::async_trait]
    impl mesh_providers::DriverSession for HungDriver {
        async fn warm_up(&self) -> Result<(), mesh_providers::ProviderError> {
            Ok(())
        }
        async fn send_turn(
            &self,
            _input: mesh_providers::TurnInput,
        ) -> Result<(), mesh_providers::ProviderError> {
            Ok(())
        }
        async fn steer(
            &self,
            _input: &mesh_providers::TurnInput,
        ) -> Result<(), mesh_providers::ProviderError> {
            Ok(())
        }
        async fn interrupt(&self) -> Result<(), mesh_providers::ProviderError> {
            Ok(())
        }
        async fn compact(&self) -> Result<(), mesh_providers::ProviderError> {
            Ok(())
        }
        async fn respond_approval(
            &self,
            _approval_id: &str,
            _decision: mesh_protocol::ApprovalDecision,
        ) -> Result<(), mesh_providers::ProviderError> {
            Ok(())
        }
        async fn respond_question(
            &self,
            _question_id: &str,
            _answer: &[mesh_protocol::QuestionAnswer],
        ) -> Result<(), mesh_providers::ProviderError> {
            Ok(())
        }
        async fn set_model(
            &self,
            _model: &str,
            _effort: Option<&str>,
            _fast: bool,
            _thinking: bool,
            _context_tier: Option<&str>,
        ) -> Result<(), mesh_providers::ProviderError> {
            Ok(())
        }
        async fn set_permission(
            &self,
            _permission: PermissionMode,
        ) -> Result<(), mesh_providers::ProviderError> {
            Ok(())
        }
        async fn process_status(&self) -> mesh_providers::DriverProcessStatus {
            mesh_providers::DriverProcessStatus {
                alive: true,
                pid: None,
            }
        }
        async fn stop(&self) -> Result<(), mesh_providers::ProviderError> {
            std::future::pending::<()>().await;
            Ok(())
        }
    }

    stop_driver_bounded(Arc::new(HungDriver), Duration::from_millis(80)).await;
    Ok(())
}

#[tokio::test]
async fn history_page_preserves_latest_user_message_with_large_image() -> TestResult {
    let hub = TestHub::with_mock("big-latest-img").await?;
    let m = &hub.manager;
    let s = m
        .create_session(create_params(ProviderKind::Mock, Some("大图首页")))
        .await?;
    let user_seq = hub
        .store
        .append_event(
            Some(&s.id),
            Event::UserMessage {
                text: "看这张图".into(),
                images: vec![ImageAttachment {
                    name: "big.png".into(),
                    mime_type: "image/png".into(),
                    data_base64: "YWJj".repeat(700_000),
                }],
                send_key: None,
            },
        )
        .await?
        .seq;
    hub.store
        .append_event(
            Some(&s.id),
            Event::TurnStarted {
                turn_id: "t1".into(),
                kind: TurnKind::Chat,
            },
        )
        .await?;
    hub.store
        .append_event(
            Some(&s.id),
            Event::TurnFinished {
                turn_id: "t1".into(),
                ok: true,
                interrupted: false,
                error: None,
                duration_ms: 10,
                wait_ms: 0,
                model: None,
                provider: Some(ProviderKind::Mock),
                usage: Some(TurnUsage::default()),
                suppress_notify: false,
                git_base_sha: None,
                git_head_sha: None,
                unseen_steers: Vec::new(),
            },
        )
        .await?;
    let detail = m.get_session_detail(&s.id, None).await?;
    assert!(
        detail.events.iter().any(|e| e.seq == user_seq),
        "最新回合的大图 UserMessage 不得被 2 MiB 预算腰斩丢弃"
    );
    m.shutdown_all().await;
    Ok(())
}
