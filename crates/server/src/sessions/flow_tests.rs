//! Phase 3-C2 确定性单元测试：二段 Force Stop、斜杠命令忙态排队、
//! 跨 Agent 增量交接摘要（A→B→A 不重复且不改落盘原文）与 2 MiB 首屏预算。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{
    Event, ModelInfo, PermissionMode, ProviderInfo, ProviderKind, SessionStatus, StreamChannel,
};
use mesh_providers::{
    DriverEvent, DriverSession, ProviderError, ProviderRegistry, SessionDriver, SessionLaunchSpec,
    TurnInput,
};
use tokio::sync::{Mutex, broadcast, mpsc};

use crate::sessions::{CreateSessionParams, SessionManager, SwitchAgentParams};
use crate::storage::{SqliteStore, Store};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct ScriptedDriver {
    kind: ProviderKind,
    sent: Arc<Mutex<Vec<(ProviderKind, String)>>>,
    steered: Arc<Mutex<Vec<String>>>,
    interrupts: Arc<AtomicUsize>,
    hang_on_interrupt: bool,
    emit_tool: bool,
    support_steer: bool,
}

struct ScriptedSession {
    kind: ProviderKind,
    ext_id: String,
    tx: mpsc::UnboundedSender<DriverEvent>,
    sent: Arc<Mutex<Vec<(ProviderKind, String)>>>,
    steered: Arc<Mutex<Vec<String>>>,
    interrupts: Arc<AtomicUsize>,
    hang_on_interrupt: bool,
    emit_tool: bool,
    support_steer: bool,
}

#[async_trait]
impl DriverSession for ScriptedSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        self.sent.lock().await.push((self.kind, input.text.clone()));
        let _ = self.tx.send(DriverEvent::ExternalId {
            external_id: self.ext_id.clone(),
        });
        if self.hang_on_interrupt {
            let _ = self.tx.send(DriverEvent::ApprovalRequested {
                approval_id: "ap-hang".into(),
                tool_name: "shell".into(),
                summary: "挂死等待".into(),
                detail: None,
            });
            let _ = self.tx.send(DriverEvent::QuestionRequested {
                question_id: "q-hang".into(),
                items: vec![mesh_protocol::QuestionItem {
                    id: "qi".into(),
                    prompt: "挂死提问".into(),
                    options: Vec::new(),
                    multi_select: false,
                }],
                deferred: false,
            });
            return Ok(());
        }
        if self.emit_tool {
            let _ = self.tx.send(DriverEvent::ToolStarted {
                call_id: "tc-1".into(),
                name: "edit_file".into(),
                input_summary: "src/main.rs".into(),
            });
            let _ = self.tx.send(DriverEvent::ToolFinished {
                call_id: "tc-1".into(),
                ok: true,
                output_summary: "TOOL-OK-MARKER".into(),
                input_summary: None,
            });
        }
        let echo_text = input.text.lines().last().unwrap_or(&input.text);
        let _ = self.tx.send(DriverEvent::TextDelta {
            text: format!("{:?}:{echo_text}", self.kind),
        });
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
        Ok(())
    }

    async fn steer(&self, input: &TurnInput) -> Result<(), ProviderError> {
        if !self.support_steer {
            return Err(ProviderError::Unsupported("no steer".into()));
        }
        self.steered.lock().await.push(input.text.clone());
        Ok(())
    }

    async fn respond_approval(
        &self,
        _approval_id: &str,
        _decision: mesh_protocol::ApprovalDecision,
    ) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn respond_question(
        &self,
        _question_id: &str,
        _answer: &str,
    ) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        self.interrupts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn set_model(
        &self,
        _model: &str,
        _effort: Option<&str>,
        _fast: bool,
        _thinking: bool,
        _context_tier: Option<&str>,
    ) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn set_permission(&self, _permission: PermissionMode) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn warm_up(&self) -> Result<(), ProviderError> {
        Ok(())
    }
}

#[async_trait]
impl SessionDriver for ScriptedDriver {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn probe(&self) -> ProviderInfo {
        ProviderInfo {
            kind: self.kind,
            label: format!("{:?}", self.kind),
            protocol: "Mock".into(),
            available: true,
            version: Some("1.0".into()),
            models: vec![ModelInfo {
                id: "m-default".into(),
                label: "默认".into(),
                efforts: Vec::new(),
                default_effort: None,
                supports_fast: false,
                supports_thinking: false,
                default_thinking: false,
                supports_image: true,
                context_tiers: Vec::new(),
                default_context_tier: None,
            }],
            default_model: Some("m-default".into()),
            native_steer: self.support_steer,
            native_compact: false,
            auto_compact: mesh_providers::auto_compact::auto_compact_spec(self.kind),
            stale: None,
            checked_at: None,
        }
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let (tx, rx) = mpsc::unbounded_channel();
        let ext_id = spec
            .external_id
            .unwrap_or_else(|| format!("ext-{:?}", self.kind));
        Ok((
            Box::new(ScriptedSession {
                kind: self.kind,
                ext_id,
                tx,
                sent: Arc::clone(&self.sent),
                steered: Arc::clone(&self.steered),
                interrupts: Arc::clone(&self.interrupts),
                hang_on_interrupt: self.hang_on_interrupt,
                emit_tool: self.emit_tool,
                support_steer: self.support_steer,
            }),
            rx,
        ))
    }
}

fn driver(
    kind: ProviderKind,
    sent: Arc<Mutex<Vec<(ProviderKind, String)>>>,
    steered: Arc<Mutex<Vec<String>>>,
    interrupts: Arc<AtomicUsize>,
    hang_on_interrupt: bool,
    emit_tool: bool,
    support_steer: bool,
) -> Arc<dyn SessionDriver> {
    Arc::new(ScriptedDriver {
        kind,
        sent,
        steered,
        interrupts,
        hang_on_interrupt,
        emit_tool,
        support_steer,
    })
}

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
    wait_for(rx, |e| matches!(e, Event::TurnFinished { ok: true, .. })).await?;
    Ok(())
}

fn create_params(provider: ProviderKind, cwd: &std::path::Path) -> CreateSessionParams {
    CreateSessionParams {
        provider,
        model: None,
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        cwd: Some(cwd.to_string_lossy().into_owned()),
        title: Some("流控测试会话".into()),
        permission: Some(PermissionMode::Auto),
    }
}

async fn wait_for(
    rx: &mut broadcast::Receiver<mesh_protocol::EventEnvelope>,
    pred: impl Fn(&Event) -> bool,
) -> TestResult<mesh_protocol::EventEnvelope> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let env = rx.recv().await?;
            if pred(&env.event) {
                return Ok::<_, Box<dyn std::error::Error>>(env);
            }
        }
    })
    .await?
}

async fn temp_dirs(
    tag: &str,
) -> TestResult<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> {
    let root = std::env::temp_dir().join(format!("mesh-{tag}-{}", uuid::Uuid::new_v4()));
    let data = root.join("data");
    let work = root.join("work");
    tokio::fs::create_dir_all(&data).await?;
    tokio::fs::create_dir_all(&work).await?;
    Ok((root, data, work))
}

#[tokio::test]
async fn two_stage_force_stop_unlocks_hung_driver_and_clears_pending() -> TestResult {
    let (dir, data, work) = temp_dirs("force-stop").await?;
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let interrupts = Arc::new(AtomicUsize::new(0));
    let mut reg = ProviderRegistry::new();
    reg.register(driver(
        ProviderKind::Mock,
        Arc::default(),
        Arc::default(),
        Arc::clone(&interrupts),
        true,
        false,
        false,
    ));
    let manager = SessionManager::new(store, Arc::new(reg), data);
    let mut rx = manager.subscribe();
    let s = manager
        .create_session(create_params(ProviderKind::Mock, &work))
        .await?;

    manager.send_message(&s.id, "start", vec![], false).await?;
    wait_for(&mut rx, |e| matches!(e, Event::QuestionRequested { .. })).await?;

    // 第一段：优雅打断，驱动未响应时会话仍处于忙碌且挂有待审批/提问。
    manager.interrupt_session(&s.id).await?;
    assert_eq!(interrupts.load(Ordering::SeqCst), 1);
    let mid = manager.get_session_detail(&s.id, None, None).await?;
    assert_ne!(mid.session.status, SessionStatus::Idle);
    assert!(!mid.pending_approvals.is_empty());
    assert!(!mid.pending_questions.is_empty());

    // 第二段：Force Stop 强制分离驱动、清空悬空审批/提问、发射中断终态并恢复 Idle。
    manager.interrupt_session(&s.id).await?;
    let done = wait_for(&mut rx, |e| {
        matches!(
            e,
            Event::TurnFinished {
                ok: false,
                interrupted: true,
                ..
            }
        )
    })
    .await?;
    assert_eq!(done.session_id.as_deref(), Some(s.id.as_str()));
    let after = manager.get_session_detail(&s.id, None, None).await?;
    assert_eq!(after.session.status, SessionStatus::Idle);
    assert!(after.pending_approvals.is_empty());
    assert!(after.pending_questions.is_empty());
    assert!(manager.driver_of(&s.id).await.is_none());

    manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn busy_slash_command_queues_instead_of_steering() -> TestResult {
    let (dir, data, work) = temp_dirs("slash-q").await?;
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let steered = Arc::new(Mutex::new(Vec::new()));
    let mut reg = ProviderRegistry::new();
    reg.register(driver(
        ProviderKind::Mock,
        Arc::default(),
        Arc::clone(&steered),
        Arc::default(),
        true,
        false,
        true,
    ));
    let manager = SessionManager::new(store, Arc::new(reg), data);
    let mut rx = manager.subscribe();
    let s = manager
        .create_session(create_params(ProviderKind::Mock, &work))
        .await?;

    manager.send_message(&s.id, "busy", vec![], false).await?;
    wait_for(&mut rx, |e| matches!(e, Event::ApprovalRequested { .. })).await?;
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
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn cross_agent_handoff_injects_delta_only_once_and_preserves_raw_user_message() -> TestResult
{
    let (dir, data, work) = temp_dirs("handoff").await?;
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let sent = Arc::new(Mutex::new(Vec::new()));
    let mut reg = ProviderRegistry::new();
    reg.register(driver(
        ProviderKind::Mock,
        Arc::clone(&sent),
        Arc::default(),
        Arc::default(),
        false,
        false,
        false,
    ));
    reg.register(driver(
        ProviderKind::Claude,
        Arc::clone(&sent),
        Arc::default(),
        Arc::default(),
        false,
        true,
        false,
    ));
    let manager = SessionManager::new(store.clone(), Arc::new(reg), data);
    let mut rx = manager.subscribe();
    let s = manager
        .create_session(create_params(ProviderKind::Mock, &work))
        .await?;

    // Turn 1: A (Mock)
    send_ok(&manager, &mut rx, &s.id, "TURN1-BY-A").await?;
    // Switch A -> B (Claude)
    manager
        .switch_session_agent(switch_params(&s.id, ProviderKind::Claude))
        .await?;
    // Turn 2: B receives A's summary; Turn 3: B follow-up must NOT re-inject
    send_ok(&manager, &mut rx, &s.id, "TURN2-BY-B").await?;
    send_ok(&manager, &mut rx, &s.id, "TURN3-BY-B").await?;
    // Switch B -> A (Mock)
    manager
        .switch_session_agent(switch_params(&s.id, ProviderKind::Mock))
        .await?;
    // Turn 4: A receives ONLY B's delta; Turn 5: A follow-up must NOT re-inject
    send_ok(&manager, &mut rx, &s.id, "TURN4-BY-A").await?;
    send_ok(&manager, &mut rx, &s.id, "TURN5-BY-A").await?;

    let log = sent.lock().await;
    assert_eq!(log.len(), 5);
    assert_eq!(log[0].1, "TURN1-BY-A");
    assert!(log[1].1.contains("TURN1-BY-A") && log[1].1.ends_with("TURN2-BY-B"));
    assert_eq!(log[2].1, "TURN3-BY-B", "B 后续轮次不得重复注入交接摘要");
    assert!(
        log[3].1.contains("TURN2-BY-B")
            && log[3].1.contains("TURN3-BY-B")
            && log[3].1.contains("TOOL-OK-MARKER"),
        "切回 A 必须看到 B 的增量对话与工具结果: {}",
        log[3].1
    );
    assert!(
        !log[3].1.contains("TURN1-BY-A"),
        "切回 A 只注入离开后的增量，不得重复注入 A 自己旧轮次: {}",
        log[3].1
    );
    assert_eq!(log[4].1, "TURN5-BY-A", "A 后续轮次不得重复注入 B 的增量");
    drop(log);

    // 落盘的原始 UserMessage 绝不被注入摘要污染。
    let stored = store.list_session_events_before(&s.id, None, 100).await?;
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
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn initial_history_respects_two_mib_guard_and_keeps_latest_complete_turn() -> TestResult {
    let (dir, data, work) = temp_dirs("hist-2m").await?;
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let mut reg = ProviderRegistry::new();
    reg.register(driver(
        ProviderKind::Mock,
        Arc::default(),
        Arc::default(),
        Arc::default(),
        false,
        false,
        false,
    ));
    let manager = SessionManager::new(store.clone(), Arc::new(reg), data);
    let s = manager
        .create_session(create_params(ProviderKind::Mock, &work))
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
    let saved = store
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

    let detail = manager.get_session_detail(&s.id, None, Some(300)).await?;
    assert!(detail.has_more);
    assert_eq!(detail.events.first().map(|e| e.seq), Some(u2_seq));
    assert_eq!(detail.events.len(), 3);

    manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
