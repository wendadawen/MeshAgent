//! 断流恢复与 `SessionReset` 交接回归测试。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mesh_protocol::{Event, PermissionMode, ProviderKind};
use mesh_providers::SessionDriver;
use tokio::sync::{Mutex, broadcast};

use crate::sessions::test_support::events::wait_event;
use crate::sessions::test_support::fake_driver::{FakeDriver, FakeDriverConfig};
use crate::sessions::test_support::{TestHub, TestResult};
use crate::sessions::{SessionManager, SwitchAgentParams};

fn switch_params(session_id: &str, provider: ProviderKind) -> SwitchAgentParams {
    SwitchAgentParams {
        session_id: session_id.to_owned(),
        provider,
        model: None,
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
    }
}

async fn send_ok(
    manager: &SessionManager,
    rx: &mut broadcast::Receiver<mesh_protocol::EventEnvelope>,
    session_id: &str,
    text: &str,
) -> TestResult {
    manager
        .send_message(session_id, text, vec![], false)
        .await?;
    wait_event(rx, |env| {
        matches!(env.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn provider_unavailable_recovers_lost_user_message_on_next_turn() -> TestResult {
    let fail_open = Arc::new(AtomicBool::new(true));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let drv = Arc::new(FakeDriver::from_config(FakeDriverConfig {
        fail_open: Arc::clone(&fail_open),
        log: Arc::clone(&sent),
        ..FakeDriverConfig::new(ProviderKind::Mock)
    }));
    let hub = TestHub::with_drivers("prov-unavail", vec![drv]).await?;
    let manager = &hub.manager;
    let mut rx = manager.subscribe();
    let s = hub
        .create_session(
            ProviderKind::Mock,
            None,
            Some("CLI缺失恢复"),
            Some(PermissionMode::Auto),
        )
        .await?;

    // 首轮因 CLI 未安装/暂不可用拉起失败（ProviderUnavailable），已落盘用户输入但未送达驱动。
    manager
        .send_message(&s.id, "LOST-FIRST-PROMPT", vec![], false)
        .await?;
    let failed = wait_event(&mut rx, |env| {
        matches!(env.event, Event::TurnFinished { ok: false, .. })
    })
    .await?;
    assert!(matches!(
        failed.event,
        Event::TurnFinished {
            error: Some(ref err),
            ..
        } if err.code == mesh_protocol::ErrorCode::ProviderUnavailable
    ));
    assert!(sent.lock().await.is_empty());

    // 修复 CLI 后再续聊：必须补回上一轮丢失用户输入，且再下一轮不再重复补入。
    fail_open.store(false, Ordering::SeqCst);
    send_ok(manager, &mut rx, &s.id, "RETRY-AFTER-FIX").await?;
    send_ok(manager, &mut rx, &s.id, "CLEAN-FOLLOWUP").await?;

    let log = sent.lock().await;
    assert_eq!(log.len(), 2);
    assert!(
        log[0].contains("[用户未完成请求]\nLOST-FIRST-PROMPT")
            && log[0].ends_with("[用户最新消息]\nRETRY-AFTER-FIX"),
        "恢复后首轮应补回 ProviderUnavailable 丢失的用户消息，实际: {}",
        log[0]
    );
    assert_eq!(log[1], "CLEAN-FOLLOWUP");

    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn roundtrip_switch_session_reset_clears_profile_seq_and_preserves_early_history()
-> TestResult {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let drivers: Vec<Arc<dyn SessionDriver>> = vec![
        Arc::new(FakeDriver::from_config(FakeDriverConfig {
            log: Arc::clone(&sent),
            echo_last_line: true,
            ..FakeDriverConfig::new(ProviderKind::Mock)
        })),
        Arc::new(FakeDriver::from_config(FakeDriverConfig {
            log: Arc::clone(&sent),
            echo_last_line: true,
            ..FakeDriverConfig::new(ProviderKind::Claude)
        })),
    ];
    let hub = TestHub::with_drivers("reset-roundtrip", drivers).await?;
    let manager = &hub.manager;
    let mut rx = manager.subscribe();
    let s = hub
        .create_session(
            ProviderKind::Mock,
            None,
            Some("往返重置历史"),
            Some(PermissionMode::Auto),
        )
        .await?;

    // 1. Agent A (Mock) 完成早期历史轮次，模拟其原生线程在磁盘侧丢失（missing-thread）。
    send_ok(manager, &mut rx, &s.id, "EARLY-A-HISTORY").await?;
    {
        let live = manager.live_for(&s.id).await?;
        live.inner.lock().await.session.external_id = Some("missing-thread".into());
    }

    // 2. A -> B (Claude) 执行一轮，再 B -> A 切回（此时 A 的档案带有 missing-thread 与非零 last_seq）。
    manager
        .switch_session_agent(switch_params(&s.id, ProviderKind::Claude))
        .await?;
    send_ok(manager, &mut rx, &s.id, "MIDDLE-B-WORK").await?;
    let back = manager
        .switch_session_agent(switch_params(&s.id, ProviderKind::Mock))
        .await?;
    assert_eq!(back.external_id.as_deref(), Some("missing-thread"));

    // 3. A 冷启动续聊遇到 SessionReset：on_session_reset 同步清零 A 档案的 external_id 与 last_seq，
    //    使得 handoff 完整补入 A 的早期历史 + B 的对话，而非跳过 A 早期历史。
    send_ok(manager, &mut rx, &s.id, "RETURN-TO-A").await?;
    let log = sent.lock().await;
    let last_prompt = log.last().map(String::as_str).unwrap_or_default();
    assert!(
        last_prompt.contains("EARLY-A-HISTORY")
            && last_prompt.contains("MIDDLE-B-WORK")
            && last_prompt.ends_with("[用户最新消息]\nRETURN-TO-A"),
        "SessionReset 重建新线程后必须包含 A 的早期历史与 B 的历史，实际收到: {last_prompt}"
    );
    drop(log);

    // 验证即使此后再次发生 SessionReset，数据库中对应厂商档案的 external_id 与 last_seq 亦同步清零。
    {
        let live = manager.live_for(&s.id).await?;
        live.force_stop().await;
        live.inner.lock().await.session.external_id = Some("missing-thread".into());
        let generation = live.inner.lock().await.driver_gen;
        let (tx, pump_rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(mesh_providers::DriverEvent::SessionReset {
            reason: "模拟运行期重置".into(),
        })?;
        drop(tx);
        crate::sessions::pump::run_pump(pump_rx, manager.engine.clone(), live, generation, None)
            .await;
    }
    let mock_profile = hub
        .store
        .get_agent_profiles(&s.id)
        .await?
        .into_iter()
        .find(|p| p.provider == ProviderKind::Mock)
        .ok_or("缺少 Mock 档案")?;
    assert_eq!(mock_profile.external_id, None);
    assert_eq!(mock_profile.last_seq, 0);

    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn recover_disconnected_tail_recovers_user_message_beyond_256_events() -> TestResult {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let drv = Arc::new(FakeDriver::from_config(FakeDriverConfig {
        log: Arc::clone(&sent),
        ..FakeDriverConfig::new(ProviderKind::Mock)
    }));
    let hub = TestHub::with_drivers("long-disc", vec![drv]).await?;
    let manager = &hub.manager;
    let mut rx = manager.subscribe();
    let s = hub
        .create_session(
            ProviderKind::Mock,
            None,
            Some("超窗断流恢复"),
            Some(PermissionMode::Auto),
        )
        .await?;

    // 写入 1 条 UserMessage + 260 条 TextDelta（超出 256 扫描窗口）+ 1 条 AgentExited 断流终态。
    let mut events = Vec::with_capacity(262);
    events.push(Event::UserMessage {
        text: "LONG-TURN-ORIGIN-PROMPT".into(),
        images: vec![],
        send_key: None,
    });
    for i in 0..260 {
        events.push(Event::TextDelta {
            text: format!("part-{i};"),
        });
    }
    events.push(Event::TurnFinished {
        turn_id: "t-long-crash".into(),
        ok: false,
        interrupted: false,
        error: Some(mesh_protocol::ErrorCode::AgentExited.into()),
        duration_ms: 100,
        wait_ms: 0,
        model: None,
        provider: None,
        usage: None,
        suppress_notify: false,
        git_base_sha: None,
        git_head_sha: None,
        unseen_steers: Vec::new(),
    });
    let saved = hub.store.save_session_events(&s, events).await?;
    let origin_seq = saved[0].seq;
    let next_before_seq = saved.last().map_or(0, |e| e.seq) + 1;

    // 直接验证 recover_disconnected_tail 突破 256 事件窗口补回轮首 UserMessage 并更新 start_seq。
    let tail = crate::sessions::continuity::recover_disconnected_tail(
        &manager.engine,
        &s.id,
        next_before_seq,
    )
    .await
    .ok_or("应补回超窗断流尾部")?;
    assert_eq!(tail.start_seq, origin_seq);
    assert!(
        tail.section
            .contains("[用户未完成请求]\nLONG-TURN-ORIGIN-PROMPT")
    );
    assert!(tail.section.contains("part-259;"));

    send_ok(manager, &mut rx, &s.id, "CONTINUE-AFTER-LONG-CRASH").await?;
    let log = sent.lock().await;
    assert_eq!(log.len(), 1);
    assert!(log[0].contains("[用户未完成请求]\nLONG-TURN-ORIGIN-PROMPT"));
    assert!(log[0].ends_with("[用户最新消息]\nCONTINUE-AFTER-LONG-CRASH"));
    drop(log);

    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn explicit_retries_inject_request_once() -> TestResult {
    let cfg = FakeDriverConfig::new(ProviderKind::Mock);
    let fail = cfg.fail_open.clone();
    let log = cfg.log.clone();
    let hub = TestHub::with_drivers("retry", vec![Arc::new(FakeDriver::from_config(cfg))]).await?;
    let s = hub
        .create_session(ProviderKind::Mock, None, None, None)
        .await?;
    let mut rx = hub.manager.subscribe();
    let mut retry = None;
    for attempt in 0..6 {
        fail.store(attempt < 5, Ordering::SeqCst);
        hub.manager
            .send_observed(&s.id, "仅输出一次", vec![], false, retry.as_deref(), None)
            .await?;
        let ev = wait_event(&mut rx, |e| matches!(e.event, Event::TurnFinished { .. })).await?;
        if let Event::TurnFinished { turn_id, ok, .. } = ev.event {
            assert_eq!(ok, attempt == 5);
            retry = Some(turn_id);
        }
    }
    assert_eq!(log.lock().await[0].matches("仅输出一次").count(), 1);
    Ok(())
}
