//! 网关单测共用的内存状态与临时数据目录。

use super::*;

pub(super) struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) async fn test_app_state() -> Result<(TempDir, Arc<AppState>), String> {
    use crate::storage::SqliteStore;
    use crate::workspace::{LocalFileSystem, LocalGitOps};
    use mesh_providers::MockDriver;

    let data_dir = std::env::temp_dir().join(format!("mesh-gateway-{}", uuid::Uuid::new_v4()));
    let dir = TempDir(data_dir.clone());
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
    Ok((
        dir,
        Arc::new(AppState {
            sessions,
            fs: Arc::new(LocalFileSystem::with_data_dir(data_dir.clone())),
            git: Arc::new(LocalGitOps::with_data_dir(data_dir.clone())),
            web_preview: WebPreviewManager::new(data_dir.clone(), ephemeral_tx.clone()),
            managed_browser_mcp: Arc::new(AtomicBool::new(false)),
            bg_tasks: BackgroundTaskManager::new(ephemeral_tx.clone(), data_dir),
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
