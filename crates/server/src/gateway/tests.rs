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
            focus: crate::gateway::focus::FocusRegistry::default(),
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
    use mesh_protocol::Command;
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
        matches!(workspace::dispatch(&state, read).await, Ok(Reply::WorkspaceFile(file)) if file.path == path && file.content == "正确")
    );
    assert!(
        matches!(workspace::dispatch(&state, chunk).await, Ok(Reply::FileChunk(file)) if file.file_name == path)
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
        pending_summary: None,
        created_at: 10,
        updated_at: 20,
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

pub(super) async fn connect(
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

pub(super) async fn pub_hub(state: &AppState, scope: mesh_protocol::HubScope) -> u64 {
    let ev = mesh_protocol::Event::HubInvalidated { scope };
    state.sessions.publish_global(ev).await.unwrap();
    state.store.latest_seq().await.unwrap()
}

pub(super) async fn yield_turns() {
    for _ in 0..6 {
        tokio::task::yield_now().await;
    }
}

pub(super) async fn send_hb(tx: &BytesTx, ts: i64) {
    let frame = mesh_protocol::ClientFrame::Heartbeat { ts };
    tx.send(serde_json::to_vec(&frame).unwrap()).unwrap();
    yield_turns().await;
}
