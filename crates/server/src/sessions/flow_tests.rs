//! Phase 3-C2 确定性单元测试：二段 Force Stop、斜杠命令忙态排队、
//! 跨 Agent 增量交接摘要（A→B→A 不重复且不改落盘原文）与 2 MiB 首屏预算。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use mesh_protocol::{Event, PermissionMode, ProviderKind, SessionStatus, StreamChannel};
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
async fn two_stage_force_stop_unlocks_hung_driver_and_clears_pending() -> TestResult {
    let interrupts = Arc::new(AtomicUsize::new(0));
    let drv = Arc::new(FakeDriver::from_config(FakeDriverConfig {
        interrupts: Arc::clone(&interrupts),
        hang_on_interrupt: true,
        echo_last_line: true,
        ..FakeDriverConfig::new(ProviderKind::Mock)
    }));
    let hub = TestHub::with_drivers("force-stop", vec![drv]).await?;
    let manager = &hub.manager;
    let mut rx = manager.subscribe();
    let s = hub
        .create_session(
            ProviderKind::Mock,
            None,
            Some("流控测试会话"),
            Some(PermissionMode::Auto),
        )
        .await?;

    manager.send_message(&s.id, "start", vec![], false).await?;
    wait_event(&mut rx, |env| {
        matches!(env.event, Event::QuestionRequested { .. })
    })
    .await?;

    // 第一段：优雅打断，驱动未响应时会话仍处于忙碌且挂有待审批/提问。
    manager.interrupt_session(&s.id).await?;
    assert_eq!(interrupts.load(Ordering::SeqCst), 1);
    let mid = manager.get_session_detail(&s.id, None).await?;
    assert_ne!(mid.session.status, SessionStatus::Idle);
    assert!(!mid.pending_approvals.is_empty());
    assert!(!mid.pending_questions.is_empty());

    // 第二段：Force Stop 强制分离驱动、清空悬空审批/提问、发射中断终态并恢复 Idle。
    manager.interrupt_session(&s.id).await?;
    let done = wait_event(&mut rx, |env| {
        matches!(
            env.event,
            Event::TurnFinished {
                ok: false,
                interrupted: true,
                ..
            }
        )
    })
    .await?;
    assert_eq!(done.session_id.as_deref(), Some(s.id.as_str()));
    let after = manager.get_session_detail(&s.id, None).await?;
    assert_eq!(after.session.status, SessionStatus::Idle);
    assert!(after.pending_approvals.is_empty());
    assert!(after.pending_questions.is_empty());
    assert!(manager.driver_of(&s.id).await.is_none());

    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn busy_slash_command_queues_instead_of_steering() -> TestResult {
    let steered = Arc::new(Mutex::new(Vec::new()));
    let drv = Arc::new(FakeDriver::from_config(FakeDriverConfig {
        steered: Arc::clone(&steered),
        hang_on_interrupt: true,
        native_steer: true,
        echo_last_line: true,
        ..FakeDriverConfig::new(ProviderKind::Mock)
    }));
    let hub = TestHub::with_drivers("slash-q", vec![drv]).await?;
    let manager = &hub.manager;
    let mut rx = manager.subscribe();
    let s = hub
        .create_session(
            ProviderKind::Mock,
            None,
            Some("流控测试会话"),
            Some(PermissionMode::Auto),
        )
        .await?;

    manager.send_message(&s.id, "busy", vec![], false).await?;
    wait_event(&mut rx, |env| {
        matches!(env.event, Event::ApprovalRequested { .. })
    })
    .await?;
    // 手动将状态切回 Running 以模拟普通运行中收到斜杠命令与普通插话。
    {
        let live = manager.live_for(&s.id).await?;
        live.inner.lock().await.session.status = SessionStatus::Running;
    }

    let (q_slash, qid_slash) = manager
        .send_message(&s.id, "  /compact", vec![], true)
        .await?;
    assert!(q_slash && qid_slash.is_some(), "斜杠命令必须入队而非插话");
    let (q_custom, _) = manager.send_message(&s.id, "/clear", vec![], true).await?;
    assert!(q_custom);
    assert!(steered.lock().await.is_empty());

    // 普通文本仍可正常走轮内插话。
    let (q_plain, _) = manager
        .send_message(&s.id, "补充一句", vec![], true)
        .await?;
    assert!(!q_plain);
    assert_eq!(steered.lock().await.as_slice(), ["补充一句"]);

    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn cross_agent_handoff_injects_delta_only_once_and_preserves_raw_user_message() -> TestResult
{
    let sent = Arc::new(Mutex::new(Vec::new()));
    let drivers: Vec<Arc<dyn SessionDriver>> = vec![
        Arc::new(FakeDriver::from_config(FakeDriverConfig {
            log: Arc::clone(&sent),
            echo_last_line: true,
            ..FakeDriverConfig::new(ProviderKind::Mock)
        })),
        Arc::new(FakeDriver::from_config(FakeDriverConfig {
            log: Arc::clone(&sent),
            emit_tool: true,
            echo_last_line: true,
            ..FakeDriverConfig::new(ProviderKind::Claude)
        })),
    ];
    let hub = TestHub::with_drivers("handoff", drivers).await?;
    let manager = &hub.manager;
    let mut rx = manager.subscribe();
    let s = hub
        .create_session(
            ProviderKind::Mock,
            None,
            Some("流控测试会话"),
            Some(PermissionMode::Auto),
        )
        .await?;

    // Turn 1: A (Mock)
    send_ok(manager, &mut rx, &s.id, "TURN1-BY-A").await?;
    // Switch A -> B (Claude)
    manager
        .switch_session_agent(switch_params(&s.id, ProviderKind::Claude))
        .await?;
    // Turn 2: B receives A's summary; Turn 3: B follow-up must NOT re-inject
    send_ok(manager, &mut rx, &s.id, "TURN2-BY-B").await?;
    send_ok(manager, &mut rx, &s.id, "TURN3-BY-B").await?;
    // Switch B -> A (Mock)
    manager
        .switch_session_agent(switch_params(&s.id, ProviderKind::Mock))
        .await?;
    // Turn 4: A receives ONLY B's delta; Turn 5: A follow-up must NOT re-inject
    send_ok(manager, &mut rx, &s.id, "TURN4-BY-A").await?;
    send_ok(manager, &mut rx, &s.id, "TURN5-BY-A").await?;

    let log = sent.lock().await;
    assert_eq!(log.len(), 5);
    assert_eq!(log[0], "TURN1-BY-A");
    assert!(log[1].contains("TURN1-BY-A") && log[1].ends_with("TURN2-BY-B"));
    assert_eq!(log[2], "TURN3-BY-B", "B 后续轮次不得重复注入交接摘要");
    assert!(
        log[3].contains("TURN2-BY-B")
            && log[3].contains("TURN3-BY-B")
            && log[3].contains("TOOL-OK-MARKER"),
        "切回 A 必须看到 B 的增量对话与工具结果: {}",
        log[3]
    );
    assert!(
        !log[3].contains("TURN1-BY-A"),
        "切回 A 只注入离开后的增量，不得重复注入 A 自己旧轮次: {}",
        log[3]
    );
    assert_eq!(log[4], "TURN5-BY-A", "A 后续轮次不得重复注入 B 的增量");
    drop(log);

    // 落盘的原始 UserMessage 绝不被注入摘要污染。
    let stored = hub
        .store
        .list_session_events_before(&s.id, None, 100)
        .await?;
    let user_texts: Vec<&str> = stored
        .iter()
        .filter_map(|e| match &e.event {
            Event::UserMessage { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        user_texts,
        vec![
            "TURN1-BY-A",
            "TURN2-BY-B",
            "TURN3-BY-B",
            "TURN4-BY-A",
            "TURN5-BY-A"
        ]
    );

    // 验证 Rollback 草稿不会泄漏进交接摘要。
    let rolled = [
        mesh_protocol::EventEnvelope {
            seq: 1,
            ts: 1,
            session_id: Some(s.id.clone()),
            event: Event::TextDelta {
                text: "保留文本废稿".into(),
            },
        },
        mesh_protocol::EventEnvelope {
            seq: 2,
            ts: 2,
            session_id: Some(s.id.clone()),
            event: Event::StreamRollback {
                channel: StreamChannel::Text,
                chars: 2,
            },
        },
    ];
    let rendered =
        crate::sessions::handoff::render_handoff_delta(&rolled.iter().collect::<Vec<_>>());
    assert!(rendered.contains("保留文本") && !rendered.contains("废稿"));

    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn initial_history_respects_two_mib_guard_and_keeps_latest_complete_turn() -> TestResult {
    let hub = TestHub::with_drivers(
        "hist-2m",
        vec![Arc::new(FakeDriver::new(ProviderKind::Mock))],
    )
    .await?;
    let manager = &hub.manager;
    let s = hub
        .create_session(
            ProviderKind::Mock,
            None,
            Some("流控测试会话"),
            Some(PermissionMode::Auto),
        )
        .await?;

    // 第一轮写入超过 2 MiB 的工具输出，第二轮写入轻量完整回合（批量落盘）。
    let done = |turn_id: &str| Event::TurnFinished {
        turn_id: turn_id.into(),
        ok: true,
        interrupted: false,
        error: None,
        duration_ms: 5,
        wait_ms: 0,
        model: None,
        provider: None,
        usage: None,
        suppress_notify: false,
        git_base_sha: None,
        git_head_sha: None,
    };
    let msg = |text: &str| Event::UserMessage {
        text: text.into(),
        images: vec![],
    };
    let big_tool = |id: &str| Event::ToolFinished {
        call_id: id.into(),
        ok: true,
        output_summary: "x".repeat(1200 * 1024),
        input_summary: None,
    };
    let saved = hub
        .store
        .save_session_events(
            &s,
            vec![
                msg("OLD-BIG-TURN"),
                big_tool("b1"),
                big_tool("b2"),
                done("t1"),
                msg("NEW-COMPLETE-TURN"),
                Event::TextDelta {
                    text: "答复".into(),
                },
                done("t2"),
            ],
        )
        .await?;
    let u2_seq = saved[4].seq;

    let detail = manager.get_session_detail(&s.id, Some(300)).await?;
    assert!(detail.has_more);
    assert_eq!(detail.events.first().map(|e| e.seq), Some(u2_seq));
    assert_eq!(detail.events.len(), 3);

    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn turn_finished_records_git_commit_anchors_only_when_head_advances() -> TestResult {
    use crate::workspace::git::read_head_sha;
    use crate::workspace::test_support::{git, git_commit};

    let commit_dir = Arc::new(Mutex::new(std::path::PathBuf::new()));
    let hook_dir = Arc::clone(&commit_dir);
    let drv = Arc::new(FakeDriver::from_config(FakeDriverConfig {
        turn_hook: Some(Arc::new(move |ctx| {
            if ctx.text == "commit mid turn"
                && let Ok(dir) = hook_dir.try_lock()
            {
                std::fs::write(dir.join("a.txt"), "v2\n")
                    .map_err(|e| mesh_providers::ProviderError::Process(e.to_string()))?;
                git_commit(&dir, "commit during turn");
            }
            ctx.finish(true);
            Ok(true)
        })),
        ..FakeDriverConfig::new(ProviderKind::Mock)
    }));
    let hub = TestHub::with_drivers("turn-git-anchor", vec![drv]).await?;
    git(&hub.work_dir, &["init"]);
    std::fs::write(hub.work_dir.join("a.txt"), "v1\n")?;
    git_commit(&hub.work_dir, "init");
    let base_sha = read_head_sha(&hub.work_dir).await.ok_or("missing base")?;
    *commit_dir.lock().await = hub.work_dir.clone();

    let manager = &hub.manager;
    let mut rx = manager.subscribe();
    let s = hub
        .create_session(
            ProviderKind::Mock,
            None,
            Some("提交锚点测试"),
            Some(PermissionMode::Auto),
        )
        .await?;

    // 1) 回合未产生新提交：git_base_sha 与 git_head_sha 均为空。
    manager
        .send_message(&s.id, "no commit", vec![], false)
        .await?;
    let ev1 = wait_event(&mut rx, |env| {
        matches!(env.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert!(matches!(
        ev1.event,
        Event::TurnFinished {
            git_base_sha: None,
            git_head_sha: None,
            ..
        }
    ));

    // 2) 回合进行中产生一次新提交：收尾精确记录 base_sha..head_sha。
    manager
        .send_message(&s.id, "commit mid turn", vec![], false)
        .await?;
    let ev2 = wait_event(&mut rx, |env| {
        matches!(env.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let head_sha = read_head_sha(&hub.work_dir).await.ok_or("missing head")?;
    assert!(matches!(
        ev2.event,
        Event::TurnFinished {
            git_base_sha: Some(ref b),
            git_head_sha: Some(ref h),
            ..
        } if b == &base_sha && h == &head_sha
    ));

    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn provider_unavailable_recovers_lost_user_message_on_next_turn() -> TestResult {
    use std::sync::atomic::AtomicBool;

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
