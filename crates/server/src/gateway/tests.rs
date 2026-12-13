//! 网关单测共用的内存状态与临时数据目录。

use super::*;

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
