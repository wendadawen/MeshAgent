//! 网关单测共用的内存状态与临时数据目录。

use super::*;
use mesh_protocol::Reply;
use mesh_transport::TransportError;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::Mutex;

pub(super) struct TempDir {
    pub(super) path: PathBuf,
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
    let store = Arc::new(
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
    let discovery = Discovery::new(DiscoveryMeta {
        path: data_dir.join("server.json"),
        ws_url: "ws://127.0.0.1:0".into(),
        listen_addr: "127.0.0.1:0".into(),
        node_id: meta.node_id.clone(),
        pub_key: auth.pub_key_base64(),
        pid: std::process::id(),
        version: meta.version.clone(),
        embedded: false,
    });
    let bg_tasks = BackgroundTaskManager::new(ephemeral_tx.clone(), data_dir.clone());
    sessions.bind_background_tasks(&bg_tasks);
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
            web_preview: WebPreviewManager::new(data_dir),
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
            idempotency: Arc::new(new_gateway_idempotency_cache()),
            detached_tasks: Arc::new(DetachedTasks::default()),
            archive_locks: crate::util::KeyedLocks::default(),
            focus: crate::gateway::focus::FocusRegistry::default(),
            desktop_browser_conn: std::sync::Mutex::new(None),
            lan_addrs: crate::gateway::LanAddrsSnapshot::default(),
            on_session_unarchived: None,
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
async fn workspace_file_and_chunk_keep_leading_and_trailing_spaces() {
    let (_dir, state) = test_app_state().await.unwrap();
    let sid = new_test_session(&state).await.id;
    let root = state.sessions.session_working_dir(&sid).await.unwrap();
    let path = " 报告.txt ";
    tokio::fs::create_dir_all(&root).await.unwrap();
    tokio::fs::write(root.join(path), "正确").await.unwrap();
    tokio::fs::write(root.join(path.trim()), "错误")
        .await
        .unwrap();
    assert!(
        matches!(workspace::read_file(&state, &sid, path).await, Ok(Reply::WorkspaceFile(file)) if file.path == path && file.content == "正确")
    );
    assert!(
        matches!(workspace::read_file_chunk(&state, &sid, path, 0, None).await, Ok(Reply::FileChunk(file)) if file.file_name == path)
    );
}

#[tokio::test]
async fn startup_resets_stale_busy_state_before_restored_wakes() {
    use mesh_protocol::SessionStatus;
    let (_dir, state) = test_app_state().await.unwrap();
    let mut session = new_test_session(&state).await;
    session.status = SessionStatus::Running;
    state
        .store
        .save_session_events(
            &session,
            vec![mesh_protocol::Event::TurnStarted {
                turn_id: "running".into(),
                kind: mesh_protocol::TurnKind::Chat,
            }],
        )
        .await
        .unwrap();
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
    pub(super) arm_next_event: std::sync::atomic::AtomicBool,
    pub(super) poisoned: std::sync::atomic::AtomicBool,
    pub(super) entered: Notify,
    pub(super) release: Notify,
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

#[derive(Default)]
struct ChannelSpy {
    delivered: AtomicUsize,
    reentered_after: AtomicUsize,
    recv_active: AtomicBool,
    changed: Notify,
}

impl ChannelSpy {
    async fn wait_until(&self, mut pred: impl FnMut() -> bool) {
        within(async {
            loop {
                let notified = self.changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if pred() {
                    return;
                }
                notified.await;
            }
        })
        .await;
    }
}

struct RecvGuard<'a>(&'a ChannelSpy);
impl Drop for RecvGuard<'_> {
    fn drop(&mut self) {
        self.0.recv_active.store(false, Ordering::SeqCst);
        self.0.changed.notify_waiters();
    }
}

pub(super) struct TestInput {
    tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    sent: AtomicUsize,
    spy: Arc<ChannelSpy>,
}

impl TestInput {
    pub(super) fn send(
        &self,
        bytes: Vec<u8>,
    ) -> Result<(), tokio::sync::mpsc::error::SendError<Vec<u8>>> {
        self.sent.fetch_add(1, Ordering::SeqCst);
        self.tx.send(bytes)
    }

    pub(super) async fn send_and_wait_processed(&self, bytes: Vec<u8>) {
        let target = self.sent.fetch_add(1, Ordering::SeqCst) + 1;
        self.tx.send(bytes).unwrap();
        self.spy
            .wait_until(|| self.spy.reentered_after.load(Ordering::SeqCst) >= target)
            .await;
    }

    pub(super) async fn wait_revocation_queued(&self, auth: &AuthService) {
        self.spy
            .wait_until(|| {
                !self.spy.recv_active.load(Ordering::SeqCst) && auth.revocation_subscribers() == 0
            })
            .await;
    }
}

pub(super) struct TestChannel {
    incoming: Mutex<tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>>,
    sent_tx: tokio::sync::mpsc::UnboundedSender<mesh_protocol::ServerFrame>,
    gate: Option<Arc<SendGate>>,
    on_unlock: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    spy: Arc<ChannelSpy>,
}

impl TestChannel {
    pub(super) fn pair(
        gate: Option<Arc<SendGate>>,
        on_unlock: Option<Box<dyn FnOnce() + Send>>,
    ) -> (Box<dyn mesh_transport::Channel>, TestInput, FrameRx) {
        let (in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel();
        let spy = Arc::new(ChannelSpy::default());
        let ch = Self {
            incoming: Mutex::new(in_rx),
            sent_tx: out_tx,
            gate,
            on_unlock: std::sync::Mutex::new(on_unlock),
            spy: Arc::clone(&spy),
        };
        let input = TestInput {
            tx: in_tx,
            sent: AtomicUsize::new(0),
            spy,
        };
        (Box::new(ch), input, out_rx)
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
        let mut rx = self.incoming.lock().await;
        let done = self.spy.delivered.load(Ordering::SeqCst);
        self.spy.reentered_after.store(done, Ordering::SeqCst);
        self.spy.recv_active.store(true, Ordering::SeqCst);
        self.spy.changed.notify_waiters();
        let _guard = RecvGuard(&self.spy);
        let item = rx.recv().await;
        if item.is_some() {
            self.spy.delivered.fetch_add(1, Ordering::SeqCst);
        }
        Ok(item)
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

pub(super) async fn within<T>(fut: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(3), fut)
        .await
        .unwrap()
}

pub(super) fn seed_session(
    id: &str,
    parent_id: Option<&str>,
    permission: mesh_protocol::PermissionMode,
    archived: bool,
) -> mesh_protocol::Session {
    mesh_protocol::Session {
        id: id.to_owned(),
        title: format!("会话-{id}"),
        provider: mesh_protocol::ProviderKind::Mock,
        model: "mock-fast".into(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        agent_models: Default::default(),
        cwd: None,
        permission,
        status: mesh_protocol::SessionStatus::Idle,
        external_id: None,
        parent_id: parent_id.map(str::to_owned),
        archived,
        unread: false,
        pinned_at: None,
        context_used: None,
        context_limit: 0,
        auto_compact_threshold: None,
        process_alive: false,
        active_bg_tasks: 0,
        running_commands: 0,
        pending_summary: None,
        created_at: 10,
        updated_at: 20,
        last_user_message_at: 20,
    }
}

pub(super) async fn dispatch_as(
    state: &Arc<AppState>,
    principal: Option<&auth::Principal>,
    command: mesh_protocol::Command,
) -> mesh_protocol::RpcResult {
    router::dispatch(state, uuid::Uuid::nil(), principal, "local", command).await
}

pub(super) async fn pair_link(state: &AppState, name: &str) -> (mesh_protocol::LinkInfo, String) {
    let lan = ["127.0.0.1:39771".to_owned()];
    let (code, _) = state
        .auth
        .create_pairing_code("Hub", &lan, None)
        .await
        .unwrap();
    let peer = "127.0.0.1:41001";
    let pair = state
        .auth
        .redeem_pairing_code(peer, &code, name)
        .await
        .unwrap();
    state.auth.authenticate(peer, &pair.1).await.unwrap();
    pair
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

pub(super) async fn connect(
    state: &Arc<AppState>,
    gate: Option<Arc<SendGate>>,
    token: String,
    since_seq: Option<u64>,
) -> (tokio::task::JoinHandle<()>, TestInput, FrameRx, u64) {
    let (ch, tx, mut rx) = TestChannel::pair(gate, None);
    let task = tokio::spawn(stream::handle_connection(ch, Arc::clone(state)));
    tx.send(encode_hello(Some(token), since_seq)).unwrap();
    let mesh_protocol::ServerFrame::Welcome { latest_seq, .. } = next_frame(&mut rx).await else {
        panic!("首帧应为 Welcome");
    };
    (task, tx, rx, latest_seq)
}

pub(super) async fn pub_hub(state: &AppState, scope: mesh_protocol::HubScope) -> u64 {
    let ev = mesh_protocol::Event::HubInvalidated { scope };
    state.sessions.publish_global(ev).await.unwrap();
    state.store.latest_seq().await.unwrap()
}

pub(super) async fn send_hb(tx: &TestInput, ts: i64) {
    let frame = mesh_protocol::ClientFrame::Heartbeat { ts };
    tx.send_and_wait_processed(serde_json::to_vec(&frame).unwrap())
        .await;
}
