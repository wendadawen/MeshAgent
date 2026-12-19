//! 网关单测共用的内存状态与临时数据目录。

use super::*;
use mesh_protocol::Reply;
use mesh_transport::TransportError;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;

pub(super) struct TempDir {
    path: PathBuf,
    bg_tasks: Option<Arc<BackgroundTaskManager>>,
    _shutdown_tx: watch::Sender<bool>,
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Some(bg) = self.bg_tasks.take() {
            bg.begin_shutdown();
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub(super) async fn test_app_state() -> Result<(TempDir, Arc<AppState>), String> {
    use crate::storage::SqliteStore;
    use crate::workspace::{LocalFileSystem, LocalGitOps};
    use mesh_providers::MockDriver;

    let data_dir = std::env::temp_dir().join(format!("mesh-gateway-{}", uuid::Uuid::new_v4()));
    let store: Arc<dyn Store> = Arc::new(
        SqliteStore::open_in_memory()
            .await
            .map_err(|e| e.to_string())?,
    );
    let auth = Arc::new(
        AuthService::open(Arc::clone(&store), &data_dir)
            .await
            .map_err(|e| e.to_string())?,
    );
    let settings = SettingsService::load(Arc::clone(&store), "TestHub".into())
        .await
        .map_err(|e| e.to_string())?;
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(MockDriver::new()));
    let providers = Arc::new(registry);
    let sessions = Arc::new(SessionManager::new(
        Arc::clone(&store),
        Arc::clone(&providers),
        data_dir.clone(),
    ));
    let (ephemeral_tx, _) = broadcast::channel(32);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let meta = ServerMeta {
        node_id: auth.node_id().to_owned(),
        version: crate::server_version(),
        platform: std::env::consts::OS.to_owned(),
        data_dir: data_dir.display().to_string(),
        log_path: data_dir.join("server.log").display().to_string(),
    };
    let discovery = Discovery::new(
        data_dir.join("server.json"),
        "ws://127.0.0.1:0".into(),
        "127.0.0.1:0".into(),
        meta.node_id.clone(),
        auth.pub_key_base64(),
        std::process::id(),
    );
    let bg_tasks = BackgroundTaskManager::new(ephemeral_tx.clone(), data_dir.clone());
    let bg_mcp = BgMcpServer::start(Arc::clone(&bg_tasks), data_dir.clone()).await?;
    let dir = TempDir {
        path: data_dir.clone(),
        bg_tasks: Some(Arc::clone(&bg_tasks)),
        _shutdown_tx: shutdown_tx,
    };
    Ok((
        dir,
        Arc::new(AppState {
            sessions,
            fs: Arc::new(LocalFileSystem::with_data_dir(data_dir.clone())),
            git: Arc::new(LocalGitOps::with_data_dir(data_dir.clone())),
            web_preview: WebPreviewManager::new(data_dir, ephemeral_tx.clone()),
            web_proxy: None,
            bg_tasks,
            bg_mcp,
            ephemeral_tx,
            providers,
            auth,
            store,
            settings,
            discovery,
            meta,
            listen_addr: "127.0.0.1:0".into(),
            stop_request: Arc::new(Notify::new()),
            pre_hello_conns: Arc::new(Semaphore::new(64)),
            unauth_conns: Arc::new(Semaphore::new(16)),
            shutdown_rx,
            idempotency: Arc::new(IdempotencyCache::new()),
            detached_tasks: Arc::new(DetachedTasks::default()),
            archive_locks: ArchiveLocks::default(),
        }),
    ))
}

#[test]
fn discovery_cleanup_only_removes_owned_pid() -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("mesh-disc-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("server.json");
    std::fs::write(&path, r#"{"pid": 999999}"#).map_err(|e| e.to_string())?;
    // 非本进程写入的 server.json 不能被误删。
    remove_discovery_if_owned(&path, 123456);
    assert!(path.exists());
    // 属于本进程的 server.json 应立即删除。
    remove_discovery_if_owned(&path, 999999);
    assert!(!path.exists());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn archive_revokes_parent_and_child_bg_tokens_and_settings_sync_cache() -> Result<(), String>
{
    use std::collections::BTreeMap;

    use mesh_protocol::{Command, ProviderKind, RpcResult};

    let (dir, state) = test_app_state().await?;
    let (link, _) = pair_link(&state, "测试端").await;
    let principal = auth::Principal { link_id: link.id };

    // 1. UpdateHubSettings 同步 delegated_models 内存缓存与 browser_mcp_enabled 开关。
    let updated = router::dispatch(
        &state,
        uuid::Uuid::nil(),
        Some(&principal),
        "local",
        Command::UpdateHubSettings {
            name: None,
            idle_minutes: None,
            delegated_models: Some(BTreeMap::from([(
                ProviderKind::Mock,
                vec!["mock-fast".into()],
            )])),
            relay_url: None,
            auto_compact: None,
            browser_mcp_enabled: Some(false),
            hidden_models: None,
            pinned_models: None,
        },
    )
    .await;
    assert!(matches!(
        updated,
        RpcResult::Ok(ref r) if matches!(r.as_ref(), Reply::HubSettings(s) if !s.browser_mcp_enabled)
    ));
    let delegated = state
        .sessions
        .delegated_models()
        .await
        .map_err(|e| e.to_string())?;
    assert!(delegated.contains_key(&ProviderKind::Mock));

    // 2. 归档根会话时同步吊销父/子会话的 bg-tokens 私有凭据文件。
    let parent = new_test_session(&state).await;
    let child = new_test_child(&state, &parent.id).await;

    let token_path = |sid: &str| -> Result<PathBuf, String> {
        let server = state
            .bg_mcp
            .mcp_for_session(sid, dir.path.clone())
            .ok_or("签发 bg_mcp 令牌失败")?;
        let pair = server
            .args
            .windows(2)
            .find(|w| w[0] == "--token-file")
            .ok_or("缺少 --token-file")?;
        Ok(PathBuf::from(&pair[1]))
    };
    let parent_token = token_path(&parent.id)?;
    let child_token = token_path(&child.id)?;
    assert!(parent_token.exists() && child_token.exists());

    let archived = router::dispatch(
        &state,
        uuid::Uuid::nil(),
        Some(&principal),
        "local",
        Command::ArchiveSession {
            session_id: parent.id.clone(),
            archived: true,
        },
    )
    .await;
    assert!(matches!(archived, RpcResult::Ok(_)));
    assert!(!parent_token.exists(), "归档后父会话 bg 令牌文件必须被回收");
    assert!(!child_token.exists(), "归档后子会话 bg 令牌文件必须被回收");
    Ok(())
}

pub(super) async fn new_test_session(state: &AppState) -> mesh_protocol::Session {
    state
        .sessions
        .create_session(crate::sessions::CreateSessionParams {
            provider: mesh_protocol::ProviderKind::Mock,
            model: Some("mock-fast".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            title: Some("工作区回归测试".into()),
            permission: None,
        })
        .await
        .unwrap()
}

pub(super) async fn new_test_child(state: &AppState, parent_id: &str) -> mesh_protocol::Session {
    state
        .sessions
        .create_child_session(crate::sessions::CreateChildParams {
            id: uuid::Uuid::new_v4().to_string(),
            parent_id: parent_id.into(),
            title: "子会话测试".into(),
            provider: mesh_protocol::ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            permission: mesh_protocol::PermissionMode::Auto,
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn archive_cleanup_survives_dropped_caller_and_partial_failure() {
    let (_dir, state) = test_app_state().await.unwrap();
    let session = new_test_session(&state).await;
    let sid = &session.id;
    let schedule = || {
        state
            .bg_tasks
            .schedule_timer(sid, None, 3600, "稍后通知".into())
    };
    schedule().await.unwrap();
    workspace::cleanup_if_archived(&state, sid).await;
    assert_eq!(
        state.bg_tasks.list(sid).await.len(),
        1,
        "未提交时不能误清理"
    );
    let mut events = state.ephemeral_tx.subscribe();
    // 模拟连接的取消分支丢弃正在等待的归档任务句柄。
    drop(router::spawn_archive(state.clone(), sid.clone(), true));
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let env = events.recv().await.unwrap();
            if env.session_id.as_ref() == Some(sid)
                && matches!(env.event, mesh_protocol::Event::BgTasksChanged)
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(
        state
            .store
            .get_session(sid)
            .await
            .unwrap()
            .unwrap()
            .archived
    );
    assert!(state.bg_tasks.list(sid).await.is_empty());
    // 已归档会话必须拒绝晚到后台任务；重复清理无害。
    assert!(schedule().await.is_err());
    state.bg_tasks.reopen_session(sid);
    schedule().await.unwrap();
    workspace::cleanup_if_archived(&state, sid).await;
    workspace::cleanup_if_archived(&state, sid).await;
    assert!(state.bg_tasks.list(sid).await.is_empty());
}

#[tokio::test]
async fn workspace_file_and_chunk_keep_leading_and_trailing_spaces() {
    use mesh_protocol::{Command, RpcResult};
    let (_dir, state) = test_app_state().await.unwrap();
    let sid = new_test_session(&state).await.id;
    let root = state.sessions.session_working_dir(&sid).await.unwrap();
    let path = " 报告.txt ";
    tokio::fs::create_dir_all(&root).await.unwrap();
    tokio::fs::write(root.join(path), "正确").await.unwrap();
    tokio::fs::write(root.join(path.trim()), "错误")
        .await
        .unwrap();
    let read = Command::WorkspaceReadFile {
        session_id: sid.clone(),
        path: path.into(),
    };
    let chunk = Command::WorkspaceReadFileChunk {
        session_id: sid,
        path: path.into(),
        offset: 0,
        revision: None,
    };
    assert!(
        matches!(workspace::dispatch(&state, read).await, RpcResult::Ok(reply) if matches!(reply.as_ref(), Reply::WorkspaceFile(file) if file.path == path && file.content == "正确"))
    );
    assert!(
        matches!(workspace::dispatch(&state, chunk).await, RpcResult::Ok(reply) if matches!(reply.as_ref(), Reply::FileChunk(file) if file.file_name == path))
    );
}

#[tokio::test]
async fn startup_resets_stale_busy_state_before_restored_wakes() {
    use mesh_protocol::SessionStatus;
    let (_dir, state) = test_app_state().await.unwrap();
    let mut session = new_test_session(&state).await;
    session.status = SessionStatus::Running;
    state.store.save_session(&session).await.unwrap();
    let sessions = SessionManager::new(
        state.store.clone(),
        state.providers.clone(),
        PathBuf::from(&state.meta.data_dir),
    );
    prepare_sessions(state.store.clone(), &sessions, "测试".into())
        .await
        .unwrap();
    let restored = sessions.get_session(&session.id).await.unwrap();
    assert_eq!(restored.status, SessionStatus::Idle);
    let last = state
        .store
        .list_session_events_before(&session.id, None, 1)
        .await
        .unwrap();
    assert!(matches!(
        last[0].event,
        mesh_protocol::Event::TurnFinished {
            interrupted: true,
            ..
        }
    ));
}

#[derive(Default)]
pub(super) struct SendGate {
    arm_next_event: std::sync::atomic::AtomicBool,
    poisoned: std::sync::atomic::AtomicBool,
    entered: Notify,
    release: Notify,
}

struct PoisonGuard<'a>(&'a SendGate, bool);
impl Drop for PoisonGuard<'_> {
    fn drop(&mut self) {
        if !self.1 {
            self.0.poisoned.store(true, Ordering::SeqCst);
        }
    }
}

type FrameRx = tokio::sync::mpsc::UnboundedReceiver<mesh_protocol::ServerFrame>;
type BytesTx = tokio::sync::mpsc::UnboundedSender<Vec<u8>>;

pub(super) struct TestChannel {
    incoming: Mutex<tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>>,
    sent_tx: tokio::sync::mpsc::UnboundedSender<mesh_protocol::ServerFrame>,
    gate: Option<Arc<SendGate>>,
    on_unlock: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl TestChannel {
    pub(super) fn pair(
        gate: Option<Arc<SendGate>>,
        on_unlock: Option<Box<dyn FnOnce() + Send>>,
    ) -> (Box<dyn mesh_transport::Channel>, BytesTx, FrameRx) {
        let (in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel();
        let ch = Self {
            incoming: Mutex::new(in_rx),
            sent_tx: out_tx,
            gate,
            on_unlock: std::sync::Mutex::new(on_unlock),
        };
        (Box::new(ch), in_tx, out_rx)
    }
}

#[async_trait::async_trait]
impl mesh_transport::Channel for TestChannel {
    async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
        let frame: mesh_protocol::ServerFrame =
            serde_json::from_slice(&payload).map_err(|e| TransportError::Codec(e.to_string()))?;
        if let Some(gate) = &self.gate {
            if gate.poisoned.load(Ordering::SeqCst) {
                return Err(TransportError::Closed);
            }
            if matches!(frame, mesh_protocol::ServerFrame::Event { .. })
                && gate.arm_next_event.swap(false, Ordering::SeqCst)
            {
                let mut guard = PoisonGuard(gate, false);
                gate.entered.notify_one();
                gate.release.notified().await;
                guard.1 = true;
            }
        }
        let _ = self.sent_tx.send(frame);
        Ok(())
    }
    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(self.incoming.lock().await.recv().await)
    }
    async fn close(&self) -> Result<(), TransportError> {
        Ok(())
    }
    fn peer_label(&self) -> String {
        "127.0.0.1:41001".into()
    }
    async fn unlock_large_frames(&self) -> Result<(), TransportError> {
        if let Some(hook) = self.on_unlock.lock().ok().and_then(|mut g| g.take()) {
            hook();
        }
        Ok(())
    }
}

async fn within<T>(fut: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(3), fut)
        .await
        .unwrap()
}

pub(super) async fn pair_link(state: &AppState, name: &str) -> (mesh_protocol::LinkInfo, String) {
    let (code, _) = state
        .auth
        .create_pairing_code("Hub", &[], None)
        .await
        .unwrap();
    let peer = "127.0.0.1:41001";
    state
        .auth
        .redeem_pairing_code(peer, &code, name)
        .await
        .unwrap()
}

pub(super) fn encode_hello(token: Option<String>, since_seq: Option<u64>) -> Vec<u8> {
    let f = mesh_protocol::ClientFrame::Hello {
        protocol_version: mesh_protocol::PROTOCOL_VERSION,
        token,
        since_seq,
    };
    serde_json::to_vec(&f).unwrap()
}

pub(super) async fn next_frame(rx: &mut FrameRx) -> mesh_protocol::ServerFrame {
    within(rx.recv()).await.unwrap()
}

async fn connect(
    state: &Arc<AppState>,
    gate: Option<Arc<SendGate>>,
    token: String,
    since_seq: Option<u64>,
) -> (tokio::task::JoinHandle<()>, BytesTx, FrameRx, u64) {
    let (ch, tx, mut rx) = TestChannel::pair(gate, None);
    let task = tokio::spawn(stream::handle_connection(ch, Arc::clone(state)));
    tx.send(encode_hello(Some(token), since_seq)).unwrap();
    let mesh_protocol::ServerFrame::Welcome { latest_seq, .. } = next_frame(&mut rx).await else {
        panic!("首帧应为 Welcome");
    };
    (task, tx, rx, latest_seq)
}

async fn pub_hub(state: &AppState, scope: mesh_protocol::HubScope) -> u64 {
    let ev = mesh_protocol::Event::HubInvalidated { scope };
    state.sessions.publish_global(ev).await.unwrap();
    state.store.latest_seq().await.unwrap()
}

async fn yield_turns() {
    for _ in 0..6 {
        tokio::task::yield_now().await;
    }
}

async fn send_hb(tx: &BytesTx, ts: i64) {
    let frame = mesh_protocol::ClientFrame::Heartbeat { ts };
    tx.send(serde_json::to_vec(&frame).unwrap()).unwrap();
    yield_turns().await;
}

#[tokio::test]
async fn control_preempts_data_and_revocation_never_poisons_inflight_send() {
    use mesh_protocol::{ErrorCode, HubScope, ServerFrame};
    let (_dir, state) = test_app_state().await.unwrap();
    let (admin, _) = pair_link(&state, "主端").await;
    let (victim, token) = pair_link(&state, "受测端").await;
    let gate = Arc::<SendGate>::default();
    let (conn, in_tx, mut out, _) = connect(&state, Some(Arc::clone(&gate)), token, None).await;

    // 1. 首条在途 Event 阻塞期间排队多条 Event 与 Heartbeat：HeartbeatAck 严格插队先于排队 Event。
    gate.arm_next_event.store(true, Ordering::SeqCst);
    pub_hub(&state, HubScope::Links).await;
    within(gate.entered.notified()).await;
    pub_hub(&state, HubScope::Mcps).await;
    pub_hub(&state, HubScope::Settings).await;
    send_hb(&in_tx, 77).await;
    gate.release.notify_one();
    let mut kinds = Vec::new();
    for _ in 0..4 {
        kinds.push(match next_frame(&mut out).await {
            ServerFrame::Event { .. } => "ev",
            ServerFrame::HeartbeatAck { ts: 77 } => "hb",
            other => panic!("意外帧: {other:?}"),
        });
    }
    assert_eq!(kinds, ["ev", "hb", "ev", "ev"]);

    // 2. 在途 Event 发送中撤销：不 Drop 在途 send 置毒通道，完成后立刻送达 Rejected 且不泄出后续事件。
    gate.arm_next_event.store(true, Ordering::SeqCst);
    pub_hub(&state, HubScope::Links).await;
    within(gate.entered.notified()).await;
    pub_hub(&state, HubScope::Providers).await;
    assert!(state.auth.revoke_link(&admin.id, &victim.id).await.unwrap());
    yield_turns().await;
    assert!(!gate.poisoned.load(Ordering::SeqCst));
    gate.release.notify_one();
    let f1 = next_frame(&mut out).await;
    let f2 = next_frame(&mut out).await;
    assert!(matches!(f1, ServerFrame::Event { .. }));
    assert!(matches!(f2, ServerFrame::Rejected { error } if error.code == ErrorCode::Unauthorized));
    within(conn).await.unwrap();
    assert!(out.try_recv().is_err());
}

#[tokio::test]
async fn welcome_visible_latest_seq_and_small_batch_catchup_with_heartbeat() {
    use mesh_protocol::{Event, HubScope, ServerFrame};
    let (_dir, state) = test_app_state().await.unwrap();
    let (_, token) = pair_link(&state, "客户端").await;
    let parent = new_test_session(&state).await;
    let child = new_test_child(&state, &parent.id).await;
    let (store, mut visible_seq, mut raw_seq) = (state.store.as_ref(), 0, 0);
    for i in 0..20 {
        let ev = Event::TextDelta {
            text: format!("v{i}"),
        };
        visible_seq = store.append_event(Some(&parent.id), ev).await.unwrap().seq;
    }
    for i in 0..3 {
        let ev = Event::TextDelta {
            text: format!("c{i}"),
        };
        raw_seq = store.append_event(Some(&child.id), ev).await.unwrap().seq;
    }
    // 校验 list_recent_events 按 seq DESC 返回且支持游标向前翻页。
    let recent = store.list_recent_events(None, 3).await.unwrap();
    let seqs: Vec<u64> = recent.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, vec![raw_seq, raw_seq - 1, raw_seq - 2]);
    let prev = store.list_recent_events(Some(seqs[2]), 2).await.unwrap();
    assert!(prev.len() == 2 && prev[0].seq > prev[1].seq && prev[0].seq < seqs[2]);

    // 1. since_seq == visible_seq：Welcome 下发 visible_seq 并跳过无效补齐直入实时流。
    let (c1, in1, mut out1, w1) = connect(&state, None, token.clone(), Some(visible_seq)).await;
    assert_eq!(w1, visible_seq);
    send_hb(&in1, 11).await;
    let ack = next_frame(&mut out1).await;
    assert!(matches!(ack, ServerFrame::HeartbeatAck { ts: 11 }));
    let live_seq = pub_hub(&state, HubScope::Settings).await;
    let ev = next_frame(&mut out1).await;
    assert!(matches!(ev, ServerFrame::Event { envelope } if envelope.seq == live_seq));
    drop(in1);
    within(c1).await.unwrap();

    // 2. since_seq = 0 积压 >16 条事件：小批追赶及时让出主循环，心跳应答插队先于全量补齐送达。
    let gate = Arc::<SendGate>::default();
    gate.arm_next_event.store(true, Ordering::SeqCst);
    let (c2, in2, mut out2, w2) = connect(&state, Some(Arc::clone(&gate)), token, Some(0)).await;
    assert_eq!(w2, live_seq);
    within(gate.entered.notified()).await;
    send_hb(&in2, 99).await;
    gate.release.notify_one();
    let mut before_ack = 0usize;
    while !matches!(
        next_frame(&mut out2).await,
        ServerFrame::HeartbeatAck { ts: 99 }
    ) {
        before_ack += 1;
    }
    assert!(before_ack <= 2, "前置事件过多: {before_ack}");
    drop(in2);
    within(c2).await.unwrap();
}
