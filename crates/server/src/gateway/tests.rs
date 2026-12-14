//! 网关单测共用的内存状态与临时数据目录。

use super::*;
use mesh_protocol::Reply;

pub(super) struct TempDir {
    path: PathBuf,
    stop: Option<Arc<Notify>>,
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.notify_waiters();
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
    let (_, shutdown_rx) = watch::channel(false);
    let meta = ServerMeta {
        node_id: auth.node_id().to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        platform: std::env::consts::OS.to_owned(),
        data_dir: data_dir.display().to_string(),
        log_path: data_dir.join("server.log").display().to_string(),
    };
    let discovery = Discovery {
        path: data_dir.join("server.json"),
        ws_url: "ws://127.0.0.1:0".into(),
        listen_addr: "127.0.0.1:0".into(),
        node_id: meta.node_id.clone(),
        pub_key: auth.pub_key_base64(),
        pid: std::process::id(),
        write_lock: Mutex::new(()),
        write_seq: AtomicU64::new(0),
    };
    let bg_tasks = BackgroundTaskManager::new(ephemeral_tx.clone(), data_dir.clone());
    let bg_mcp = BgMcpServer::start(Arc::clone(&bg_tasks), data_dir.clone()).await?;
    let dir = TempDir {
        path: data_dir.clone(),
        stop: Some(bg_mcp.shutdown_handle()),
    };
    Ok((
        dir,
        Arc::new(AppState {
            sessions,
            fs: Arc::new(LocalFileSystem::with_data_dir(data_dir.clone())),
            git: Arc::new(LocalGitOps::with_data_dir(data_dir.clone())),
            web_preview: WebPreviewManager::new(data_dir, ephemeral_tx.clone()),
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
            idempotency: IdempotencyCache::new(),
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

    use crate::sessions::{CreateChildParams, CreateSessionParams};
    use mesh_protocol::{Command, PermissionMode, ProviderKind, RpcResult};

    let (dir, state) = test_app_state().await?;
    let (code, _) = state
        .auth
        .create_pairing_code("TestHub", &[], None)
        .await
        .map_err(|e| e.to_string())?;
    let (link, _) = state
        .auth
        .redeem_pairing_code("local", &code, "测试端")
        .await
        .map_err(|e| e.to_string())?;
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
            enabled_models: None,
            delegated_models: Some(BTreeMap::from([(
                ProviderKind::Mock,
                vec!["mock-fast".into()],
            )])),
            relay_url: None,
            auto_compact: None,
            browser_mcp_enabled: Some(false),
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
    let parent = state
        .sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: Some("mock-fast".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            title: Some("归档清理父".into()),
            permission: Some(PermissionMode::Auto),
        })
        .await
        .map_err(|e| e.to_string())?;
    let child = state
        .sessions
        .create_child_session(CreateChildParams {
            id: uuid::Uuid::new_v4().to_string(),
            parent_id: parent.id.clone(),
            title: "归档清理子".into(),
            provider: ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            permission: PermissionMode::Auto,
        })
        .await
        .map_err(|e| e.to_string())?;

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

async fn new_test_session(state: &AppState) -> mesh_protocol::Session {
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
    workspace::cleanup_if_archived(&state, sid, false).await;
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
    // 主会话已归档但级联报错时，仍按库中状态清理残留；重复清理无害。
    schedule().await.unwrap();
    workspace::cleanup_if_archived(&state, sid, false).await;
    workspace::cleanup_if_archived(&state, sid, false).await;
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
    let id = uuid::Uuid::new_v4();
    assert!(
        matches!(workspace::dispatch(&state, id, read).await, RpcResult::Ok(reply) if matches!(reply.as_ref(), Reply::WorkspaceFile(file) if file.path == path && file.content == "正确"))
    );
    assert!(
        matches!(workspace::dispatch(&state, id, chunk).await, RpcResult::Ok(reply) if matches!(reply.as_ref(), Reply::FileChunk(file) if file.file_name == path))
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
