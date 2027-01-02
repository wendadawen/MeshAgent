//! Server Sessions 与 SQLite 重启恢复核心缺陷永久回归测试（BUG-172/941/943/767/888/889/960）。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{
    ApprovalDecision, AutoCompactSpec, CollabTurn, CollabTurnStatus, ErrorCode, Event,
    EventEnvelope, PermissionMode, ProviderInfo, ProviderKind, QueuedMessage, Session,
    SessionStatus,
};
use mesh_providers::{
    DriverEvent, DriverProcessStatus, DriverSession, ProviderError, ProviderRegistry,
    SessionDriver, SessionLaunchSpec, TurnInput,
};
use mesh_server::sessions::{CreateSessionParams, SessionError, SessionManager, SwitchAgentParams};
use mesh_server::storage::SqliteStore;
use tokio::sync::{Mutex, Notify, broadcast, mpsc};

type TestResult = Result<(), Box<dyn std::error::Error>>;
type OpenRes =
    Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError>;

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join(format!("mesh-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct ScriptedConfig {
    prompts: Arc<Mutex<Vec<String>>>,
    stop_calls: Arc<AtomicUsize>,
    stop_notify: Arc<Notify>,
    reset_with_new_id_on_resume: bool,
    warm_up_entered: Option<Arc<Notify>>,
    status_entered: Option<Arc<Notify>>,
}

struct ScriptedDriver(ProviderKind, Arc<ScriptedConfig>);
struct ScriptedSession {
    cfg: Arc<ScriptedConfig>,
    tx: mpsc::UnboundedSender<DriverEvent>,
    initial_external_id: Option<String>,
}

#[async_trait]
impl SessionDriver for ScriptedDriver {
    fn kind(&self) -> ProviderKind {
        self.0
    }
    async fn probe(&self) -> ProviderInfo {
        ProviderInfo {
            kind: self.0,
            label: self.0.as_str().into(),
            available: true,
            version: None,
            protocol: "test".into(),
            models: vec![],
            default_model: Some("default-model".into()),
            auto_compact: AutoCompactSpec::FixedDefault {
                default_label: String::new(),
            },
            native_steer: false,
            native_compact: false,
            stale: None,
            checked_at: None,
        }
    }
    async fn open(&self, spec: SessionLaunchSpec) -> OpenRes {
        let (tx, rx) = mpsc::unbounded_channel();
        let cfg = Arc::clone(&self.1);
        let initial_external_id = spec.external_id;
        Ok((
            Box::new(ScriptedSession {
                cfg,
                tx,
                initial_external_id,
            }),
            rx,
        ))
    }
}

#[async_trait]
impl DriverSession for ScriptedSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        self.cfg.prompts.lock().await.push(input.text.clone());
        if self.initial_external_id.is_none() {
            let _ = self.tx.send(DriverEvent::ExternalId {
                external_id: "thread-old".into(),
            });
        }
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
        Ok(())
    }
    async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn interrupt(&self) -> Result<(), ProviderError> {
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
    async fn set_permission(&self, _: PermissionMode) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn compact(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn process_status(&self) -> DriverProcessStatus {
        if let Some(entered) = &self.cfg.status_entered {
            entered.notify_one();
            std::future::pending::<()>().await;
        }
        DriverProcessStatus {
            alive: true,
            pid: Some(4242),
        }
    }
    async fn warm_up(&self) -> Result<(), ProviderError> {
        if let Some(entered) = &self.cfg.warm_up_entered {
            entered.notify_one();
            std::future::pending::<()>().await;
        }
        if self.initial_external_id.is_some() && self.cfg.reset_with_new_id_on_resume {
            let _ = self.tx.send(DriverEvent::SessionReset {
                reason: "old thread missing".into(),
            });
            let _ = self.tx.send(DriverEvent::ExternalId {
                external_id: "thread-new".into(),
            });
        }
        Ok(())
    }
    async fn stop(&self) -> Result<(), ProviderError> {
        self.cfg.stop_calls.fetch_add(1, Ordering::SeqCst);
        self.cfg.stop_notify.notify_waiters();
        Ok(())
    }
}

fn registry_with(drivers: Vec<(ProviderKind, ScriptedConfig)>) -> Arc<ProviderRegistry> {
    let mut reg = ProviderRegistry::new();
    for (kind, cfg) in drivers {
        reg.register(Arc::new(ScriptedDriver(kind, Arc::new(cfg))));
    }
    Arc::new(reg)
}

async fn wait_event(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    mut pred: impl FnMut(&EventEnvelope) -> bool,
) -> Result<EventEnvelope, Box<dyn std::error::Error>> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let env = rx.recv().await?;
            if pred(&env) {
                return Ok(env);
            }
        }
    })
    .await?
}

async fn send_ok(
    manager: &SessionManager,
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
    text: &str,
) -> TestResult {
    manager.send_message(sid, text, vec![], false).await?;
    wait_event(rx, |e| {
        e.session_id.as_deref() == Some(sid)
            && matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    Ok(())
}

fn create_params(
    provider: ProviderKind,
    model: Option<&str>,
    effort: Option<&str>,
    context_tier: Option<&str>,
) -> CreateSessionParams {
    CreateSessionParams {
        provider,
        model: model.map(str::to_owned),
        effort: effort.map(str::to_owned),
        fast: false,
        thinking: false,
        context_tier: context_tier.map(str::to_owned),
        cwd: None,
        title: None,
        permission: Some(PermissionMode::Auto),
    }
}

fn mock_params() -> CreateSessionParams {
    create_params(ProviderKind::Mock, None, None, None)
}

fn seed_session(id: &str, parent_id: Option<&str>, status: SessionStatus) -> Session {
    Session {
        id: id.into(),
        title: id.into(),
        provider: ProviderKind::Mock,
        model: "default-model".into(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        agent_models: BTreeMap::new(),
        cwd: None,
        permission: PermissionMode::Auto,
        status,
        external_id: None,
        parent_id: parent_id.map(str::to_owned),
        archived: false,
        unread: false,
        pinned_at: None,
        context_used: None,
        context_limit: 0,
        auto_compact_threshold: None,
        process_alive: true,
        active_bg_tasks: 0,
        running_commands: 0,
        pending_summary: None,
        created_at: 10,
        updated_at: 10,
        last_user_message_at: 10,
    }
}

async fn open_hub(
    tag: &str,
    drivers: Vec<(ProviderKind, ScriptedConfig)>,
) -> Result<(TempDir, Arc<SqliteStore>, SessionManager), Box<dyn std::error::Error>> {
    let dir = TempDir::new(tag)?;
    let root = dir.0.clone();
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let mgr = SessionManager::new(Arc::clone(&store), registry_with(drivers), root);
    Ok((dir, store, mgr))
}

/// BUG-172: `warm_up()` 发出 `SessionReset` 后紧跟新 `ExternalId` 时，首次送达仍必须执行 `SingleAgentReset` 交接且仅消费一次。
#[tokio::test]
async fn bug172_session_reset_followed_by_new_external_id_delivers_handoff_once() -> TestResult {
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let (_dir, _store, manager) = open_hub(
        "bug172",
        vec![(
            ProviderKind::Mock,
            ScriptedConfig {
                prompts: Arc::clone(&prompts),
                reset_with_new_id_on_resume: true,
                ..ScriptedConfig::default()
            },
        )],
    )
    .await?;
    let mut rx = manager.subscribe();
    let s = manager.create_session(mock_params()).await?;
    send_ok(&manager, &mut rx, &s.id, "FIRST-TURN-HISTORY").await?;
    assert_eq!(manager.reap_idle_provider(ProviderKind::Mock).await, 1);
    send_ok(&manager, &mut rx, &s.id, "SECOND-TURN-AFTER-RESET").await?;
    send_ok(&manager, &mut rx, &s.id, "THIRD-CLEAN-TURN").await?;
    let detail = manager.get_session_detail(&s.id, None).await?;
    assert_eq!(detail.session.external_id.as_deref(), Some("thread-new"));
    let log = prompts.lock().await;
    assert_eq!(log.len(), 3);
    assert!(
        log[1].contains("[本会话底层原生线程已重置")
            && log[1].contains("FIRST-TURN-HISTORY")
            && log[1].ends_with("[用户最新消息]\nSECOND-TURN-AFTER-RESET")
    );
    assert_eq!(log[2], "THIRD-CLEAN-TURN");
    manager.shutdown_all().await;
    Ok(())
}

/// BUG-941: `ensure_driver_once` 在 `warm_up().await` 或 `process_status().await` 被取消时必须自动调用 `stop()`。
#[tokio::test]
async fn bug941_cancelling_ensure_driver_in_warm_up_and_process_status_stops_driver() -> TestResult
{
    for cancel_in_warm_up in [true, false] {
        let entered = Arc::new(Notify::new());
        let stop_calls = Arc::new(AtomicUsize::new(0));
        let stop_notify = Arc::new(Notify::new());
        let (_dir, _store, manager) = open_hub(
            "bug941",
            vec![(
                ProviderKind::Mock,
                ScriptedConfig {
                    stop_calls: Arc::clone(&stop_calls),
                    stop_notify: Arc::clone(&stop_notify),
                    warm_up_entered: cancel_in_warm_up.then(|| Arc::clone(&entered)),
                    status_entered: (!cancel_in_warm_up).then(|| Arc::clone(&entered)),
                    ..ScriptedConfig::default()
                },
            )],
        )
        .await?;
        let manager = Arc::new(manager);
        let s = manager.create_session(mock_params()).await?;
        let mgr = Arc::clone(&manager);
        let sid = s.id.clone();
        let handle = tokio::spawn(async move { mgr.wake_session(&sid).await });
        tokio::time::timeout(Duration::from_secs(3), entered.notified()).await?;

        handle.abort();
        let _ = handle.await;
        tokio::time::timeout(Duration::from_secs(3), async {
            while stop_calls.load(Ordering::SeqCst) == 0 {
                stop_notify.notified().await;
            }
        })
        .await?;
        assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
        manager.shutdown_all().await;
    }
    Ok(())
}

/// BUG-943: `spawn_idle_reaper` 在 `shutdown_all()` 与直接 `Drop` 时均立即退出并释放 `Engine` 强引用。
#[tokio::test]
async fn bug943_idle_reaper_exits_immediately_on_shutdown_and_drop() -> TestResult {
    let dir = TempDir::new("bug943")?;
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let providers = Arc::new(ProviderRegistry::new());
    let m1 = SessionManager::new(Arc::clone(&store), Arc::clone(&providers), dir.0.clone());
    assert!(Arc::strong_count(&store) >= 3);
    tokio::time::timeout(Duration::from_secs(2), m1.shutdown_all()).await?;
    assert_eq!(Arc::strong_count(&store), 2);
    drop(m1);
    assert_eq!(Arc::strong_count(&store), 1);

    let m2 = SessionManager::new(Arc::clone(&store), providers, dir.0.clone());
    assert!(Arc::strong_count(&store) >= 3);
    drop(m2);
    tokio::time::timeout(Duration::from_secs(2), async {
        while Arc::strong_count(&store) > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(Arc::strong_count(&store), 1);
    Ok(())
}

#[tokio::test]
async fn bug767_and_bug888_restart_recovery_updates_idle_queue_and_recovers_tail() -> TestResult {
    let dir = TempDir::new("bug767-888")?;
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    for (id, parent) in [("parent-busy", None), ("child-busy", Some("parent-busy"))] {
        let session = seed_session(id, parent, SessionStatus::Running);
        store.save_session(&session).await?;
    }
    for ev in [
        Event::UserMessage {
            text: "UNFINISHED-BEFORE-RESTART".into(),
            images: vec![],
            send_key: None,
        },
        Event::TurnStarted {
            turn_id: "original".into(),
            kind: mesh_protocol::TurnKind::Chat,
        },
        Event::TextDelta {
            text: "PARTIAL-OUTPUT-BEFORE-CRASH".into(),
        },
        Event::QueueUpdated {
            queue: vec![QueuedMessage {
                id: "q1".into(),
                text: "stale".into(),
                images: vec![],
                send_key: None,
            }],
            held: true,
        },
    ] {
        store.append_event(Some("parent-busy"), ev).await?;
    }

    let since_seq = store.latest_seq().await?;
    let mut reset_ids = store.reset_busy_sessions(500, &[]).await?;
    reset_ids.sort();
    assert_eq!(reset_ids, ["child-busy", "parent-busy"]);
    let child = store
        .list_session_events_before("child-busy", None, 1)
        .await?;
    assert!(child.is_empty());
    let catchup = store.list_events_since(since_seq, 100).await?;
    for id in ["parent-busy", "child-busy"] {
        assert!(catchup.iter().any(|e| matches!(
            &e.event,
            Event::SessionUpdated { session }
                if session.id == id && session.status == SessionStatus::Idle && !session.process_alive
        )));
    }
    assert!(catchup.iter().any(|e| {
        e.session_id.as_deref() == Some("parent-busy")
            && matches!(&e.event, Event::QueueUpdated { queue, held } if queue.is_empty() && !*held)
    }));
    assert!(catchup.iter().any(|e| {
        e.session_id.as_deref() == Some("parent-busy")
            && matches!(&e.event, Event::TurnFinished { turn_id, ok: false, interrupted: true, error: Some(err), .. }
                if turn_id == "original" && err.code == ErrorCode::AgentExited)
    }));

    let prompts = Arc::new(Mutex::new(Vec::new()));
    let providers = registry_with(vec![(
        ProviderKind::Mock,
        ScriptedConfig {
            prompts: Arc::clone(&prompts),
            ..ScriptedConfig::default()
        },
    )]);
    let manager = SessionManager::new(Arc::clone(&store), providers, dir.0.clone());
    let mut rx = manager.subscribe();
    send_ok(&manager, &mut rx, "parent-busy", "CONTINUE-AFTER-RESTART").await?;

    // 用户主动打断（interrupted: true, error: None）仍为硬边界，不得被续传补回。
    store
        .save_session(&seed_session("manual-stop", None, SessionStatus::Idle))
        .await?;
    for ev in [
        Event::UserMessage {
            text: "USER-CANCELLED-PROMPT".into(),
            images: vec![],
            send_key: None,
        },
        Event::TurnFinished {
            turn_id: "user-stop-1".into(),
            ok: false,
            interrupted: true,
            error: None,
            duration_ms: 10,
            wait_ms: 0,
            model: None,
            provider: None,
            usage: None,
            suppress_notify: false,
            git_base_sha: None,
            git_head_sha: None,
            unseen_steers: Vec::new(),
        },
    ] {
        store.append_event(Some("manual-stop"), ev).await?;
    }
    send_ok(&manager, &mut rx, "manual-stop", "FRESH-PROMPT-AFTER-STOP").await?;

    let log = prompts.lock().await;
    assert_eq!(log.len(), 2);
    assert!(
        log[0].contains("[用户未完成请求]\nUNFINISHED-BEFORE-RESTART")
            && log[0].contains("PARTIAL-OUTPUT-BEFORE-CRASH")
            && log[0].ends_with("[用户最新消息]\nCONTINUE-AFTER-RESTART"),
        "实际: {}",
        log[0]
    );
    assert_eq!(log[1], "FRESH-PROMPT-AFTER-STOP");
    manager.shutdown_all().await;
    Ok(())
}

/// BUG-889: 归档父会话将运行中协作轮次标为 `Interrupted` 时，必须广播 `Event::CollabTurnUpdated`。
#[tokio::test]
async fn bug889_archive_parent_broadcasts_collab_turn_updated() -> TestResult {
    let (_dir, store, manager) = open_hub(
        "bug889",
        vec![(ProviderKind::Mock, ScriptedConfig::default())],
    )
    .await?;

    let parent = manager.create_session(mock_params()).await?;
    let child = seed_session("child-archive-889", Some(&parent.id), SessionStatus::Idle);
    store.save_session(&child).await?;
    store
        .upsert_collab_turn(&CollabTurn {
            turn_id: "collab-turn-889".into(),
            parent_id: parent.id.clone(),
            child_id: child.id.clone(),
            round: 1,
            status: CollabTurnStatus::Running,
            start_seq: Some(1),
            end_seq: None,
            error: None,
            handled_at: None,
            created_at: 10,
            finished_at: None,
        })
        .await?;

    let mut rx = manager.subscribe();
    manager.archive_session(&parent.id, true).await?;
    let env = wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(parent.id.as_str())
            && matches!(&e.event, Event::CollabTurnUpdated { turn } if turn.turn_id == "collab-turn-889")
    })
    .await?;
    assert!(matches!(
        env.event,
        Event::CollabTurnUpdated { turn }
            if turn.status == CollabTurnStatus::Interrupted && turn.handled_at.is_some()
    ));
    manager.shutdown_all().await;
    Ok(())
}

/// BUG-960: 拒绝以 `-` 开头或含控制字符的 `model`/`effort`/`context_tier`，防止 CLI 选项注入。
#[tokio::test]
async fn bug960_rejects_dash_prefixed_or_control_char_model_and_effort() -> TestResult {
    let (_dir, _store, manager) = open_hub(
        "bug960",
        vec![
            (ProviderKind::Mock, ScriptedConfig::default()),
            (ProviderKind::Claude, ScriptedConfig::default()),
        ],
    )
    .await?;

    for (model, effort, tier) in [
        (Some("--dangerously-skip-permissions"), None, None),
        (Some("  -p"), None, None),
        (Some("sonnet\n--evil"), None, None),
        (Some("custom-model"), Some("--effort-inject"), None),
        (Some("custom-model"), Some("high\x00"), None),
        (Some("custom-model"), None, Some("-1m")),
    ] {
        let err = manager
            .create_session(create_params(ProviderKind::Claude, model, effort, tier))
            .await;
        assert!(matches!(err, Err(SessionError::InvalidInput(_))), "{err:?}");
    }

    let ok_params = create_params(
        ProviderKind::Claude,
        Some("custom-model-v1"),
        Some("medium"),
        None,
    );
    let ok = manager.create_session(ok_params).await?;
    assert_eq!(
        (ok.model.as_str(), ok.effort.as_deref()),
        ("custom-model-v1", Some("medium"))
    );
    let bad_switch = SwitchAgentParams {
        session_id: ok.id.clone(),
        provider: ProviderKind::Mock,
        model: Some("--bad-flag".into()),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
    };
    assert!(matches!(
        manager.switch_session_agent(bad_switch).await,
        Err(SessionError::InvalidInput(_))
    ));
    for (effort, tier) in [
        (Some("--injected-effort".into()), None),
        (None, Some("200k\n--bad".into())),
    ] {
        let res = manager
            .set_model(&ok.id, "custom-model-v2", effort, None, None, tier)
            .await;
        assert!(matches!(res, Err(SessionError::InvalidInput(_))));
    }
    let updated = manager
        .set_model(&ok.id, "custom-model-v2", None, None, None, None)
        .await?;
    assert_eq!((updated.effort, updated.context_tier), (None, None));
    manager.shutdown_all().await;
    Ok(())
}
