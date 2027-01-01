//! Hub 数据目录存储占用查询与一键瘦身 RPC 处理函数（由 `router/mod.rs` 穷尽分派）。

use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use mesh_protocol::{ErrorCode, ErrorPayload, HubStorageCleanupResult, Reply};

use crate::gateway::idempotency::run_detached;
use crate::gateway::{AppState, storage_hygiene};

/// 串行化一键瘦身流程，防止并发清理与 SQLite `VACUUM` 互相竞争。
static CLEANUP_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

async fn wait_shutdown(rx: &mut tokio::sync::watch::Receiver<bool>) {
    if rx.wait_for(|v| *v).await.is_err() {
        std::future::pending::<()>().await;
    }
}

pub(super) async fn get_hub_storage(state: &AppState) -> Result<Reply, ErrorPayload> {
    if *state.shutdown_rx.borrow() {
        return Err(ErrorPayload::new(
            ErrorCode::Disconnected,
            "Hub 正在停机，已取消存储统计",
        ));
    }
    let dir = PathBuf::from(&state.meta.data_dir);
    let stop_rx = state.shutdown_rx.clone();
    let stats = tokio::task::spawn_blocking(move || {
        storage_hygiene::inspect_storage_cancellable(&dir, &|| *stop_rx.borrow())
    })
    .await
    .map_err(|err| {
        tracing::error!("统计 Hub 存储占用任务异常中断: {err}");
        ErrorPayload::new(ErrorCode::Storage, "统计存储占用失败")
    })?;
    if *state.shutdown_rx.borrow() {
        return Err(ErrorPayload::new(
            ErrorCode::Disconnected,
            "Hub 正在停机，已取消存储统计",
        ));
    }
    Ok(Reply::HubStorage(stats))
}

fn cleanup_cancelled_err() -> ErrorPayload {
    ErrorPayload::new(ErrorCode::Disconnected, "Hub 正在停机，已终止存储清理")
}

async fn ensure_cleanup_allowed(state: &AppState, link_id: &str) -> Result<(), ErrorPayload> {
    if *state.shutdown_rx.borrow() {
        return Err(cleanup_cancelled_err());
    }
    state.auth.link(link_id).await?;
    Ok(())
}

pub(super) async fn cleanup_hub_storage(
    state: &Arc<AppState>,
    link_id: &str,
) -> Result<Reply, ErrorPayload> {
    let link_id = link_id.to_owned();
    // 纳入脱钩任务托管：确保 `CLEANUP_LOCK` 与 `detached_tasks` 持续覆盖全部文件清理与 DB 压缩，
    // 防止断连或立即停机在清理收敛前提前释放锁或 `hub.lock`。
    run_detached(state, |s| async move {
        // 排队等锁期间收到停机信号立即退出并释放 `detached_tasks` permit。
        let _guard = {
            let mut rx = s.shutdown_rx.clone();
            tokio::select! {
                biased;
                _ = wait_shutdown(&mut rx) => {
                    return Err(ErrorPayload::new(
                        ErrorCode::Disconnected,
                        "Hub 正在停机，已终止存储清理",
                    ));
                }
                guard = CLEANUP_LOCK.lock() => guard,
            }
        };
        // 拿到串行清理锁后再复核停机标志与 Link 未撤销，闭合等待锁期间并发 RevokeLink / 停机窗口。
        ensure_cleanup_allowed(&s, &link_id).await?;
        let dir = PathBuf::from(&s.meta.data_dir);

        let inspect_dir = dir.clone();
        let stop_rx = s.shutdown_rx.clone();
        let before = tokio::task::spawn_blocking(move || {
            storage_hygiene::inspect_storage_cancellable(&inspect_dir, &|| *stop_rx.borrow())
        })
        .await
        .map_err(|err| {
            tracing::error!("清理前统计 Hub 存储占用异常中断: {err}");
            ErrorPayload::new(ErrorCode::Storage, "统计存储占用失败")
        })?;

        // 磁盘统计后、真正删除文件与清理数据库前再次复核停机标志与在线态。
        ensure_cleanup_allowed(&s, &link_id).await?;
        let clean_dir = dir.clone();
        let stop_rx = s.shutdown_rx.clone();
        let _removed_files = tokio::task::spawn_blocking(move || {
            storage_hygiene::cleanup_files_cancellable(&clean_dir, &|| *stop_rx.borrow())
        })
        .await
        .map_err(|err| {
            tracing::error!("清理 Hub 缓存与快照异常中断: {err}");
            ErrorPayload::new(ErrorCode::Storage, "清理缓存文件失败")
        })?;

        ensure_cleanup_allowed(&s, &link_id).await?;
        let mut stop_rx = s.shutdown_rx.clone();
        let purged_zombie_sessions = tokio::select! {
            biased;
            _ = wait_shutdown(&mut stop_rx) => return Err(cleanup_cancelled_err()),
            res = s.store.purge_invalid_provider_sessions() => res.map_err(ErrorPayload::from)?,
        };

        // 压缩数据库前再次复核停机标志与在线态，并在等待期间响应停机早退。
        ensure_cleanup_allowed(&s, &link_id).await?;
        let mut stop_rx = s.shutdown_rx.clone();
        tokio::select! {
            biased;
            _ = wait_shutdown(&mut stop_rx) => return Err(cleanup_cancelled_err()),
            res = s.store.compact() => res.map_err(ErrorPayload::from)?,
        }

        ensure_cleanup_allowed(&s, &link_id).await?;
        let stop_rx = s.shutdown_rx.clone();
        let storage = tokio::task::spawn_blocking(move || {
            storage_hygiene::inspect_storage_cancellable(&dir, &|| *stop_rx.borrow())
        })
        .await
        .map_err(|err| {
            tracing::error!("清理后统计 Hub 存储占用异常中断: {err}");
            ErrorPayload::new(ErrorCode::Storage, "统计存储占用失败")
        })?;
        ensure_cleanup_allowed(&s, &link_id).await?;

        let reclaimed_bytes = before.total_bytes.saturating_sub(storage.total_bytes);
        tracing::info!(
            reclaimed_bytes,
            purged_zombie_sessions,
            total_bytes = storage.total_bytes,
            "已完成 Hub 存储一键瘦身"
        );
        Ok(Reply::HubStorageCleanup(HubStorageCleanupResult {
            reclaimed_bytes,
            purged_zombie_sessions,
            storage,
        }))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::tests::test_app_state;
    use std::fs;

    #[tokio::test]
    async fn hub_storage_get_and_cleanup_reclaim_cache_and_preserve_secrets()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, state) = test_app_state().await?;
        let root = PathBuf::from(&state.meta.data_dir);
        fs::create_dir_all(root.join("browser-profile/Cache"))?;
        fs::create_dir_all(root.join("browser-output/s1"))?;
        fs::create_dir_all(root.join("bg-tokens"))?;
        fs::create_dir_all(root.join("secrets"))?;
        fs::write(root.join("browser-profile/Cache/entry"), vec![b'a'; 2048])?;
        fs::write(root.join("browser-profile/Cookies"), b"login-cookie")?;
        fs::write(root.join("browser-output/s1/snap.png"), vec![b'b'; 1024])?;
        fs::write(root.join("bg-tokens/old.token"), vec![b'c'; 256])?;
        fs::write(root.join("secrets/keep.key"), b"secret")?;

        let Reply::HubStorage(before) = get_hub_storage(&state)
            .await
            .map_err(|e| format!("{e:?}"))?
        else {
            return Err("expected HubStorage reply".into());
        };
        assert_eq!(before.browser_cache_bytes, 2048);
        assert_eq!(before.browser_output_bytes, 1024);

        let (link, _) = crate::gateway::tests::pair_link(&state, "清理端").await;
        let Reply::HubStorageCleanup(result) = cleanup_hub_storage(&state, &link.id)
            .await
            .map_err(|e| format!("{e:?}"))?
        else {
            return Err("expected HubStorageCleanup reply".into());
        };
        assert_eq!(result.storage.browser_cache_bytes, 0);
        assert_eq!(result.storage.browser_output_bytes, 0);
        assert!(result.reclaimed_bytes >= 2048 + 1024 + 256);
        assert_eq!(result.purged_zombie_sessions, 0);
        assert!(root.join("browser-profile/Cookies").exists());
        assert!(root.join("secrets/keep.key").exists());
        assert!(!root.join("bg-tokens").exists());

        // 已撤销 Link 在拿到清理锁后必须立即拒绝，不得继续删除任何文件。
        let (admin, _) = crate::gateway::tests::pair_link(&state, "管理端").await;
        fs::create_dir_all(root.join("browser-output/s2"))?;
        fs::write(root.join("browser-output/s2/keep.png"), b"keep")?;
        state.auth.revoke_link(&admin.id, &link.id).await?;
        let err = cleanup_hub_storage(&state, &link.id)
            .await
            .err()
            .ok_or("已撤销 Link 必须被拒绝清理")?;
        assert_eq!(err.code, ErrorCode::Unauthorized);
        assert!(root.join("browser-output/s2/keep.png").exists());

        // 调用方中途取消后，脱钩清理仍受 detached_tasks 跟踪并在后台完整收敛。
        fs::create_dir_all(root.join("browser-profile/Cache"))?;
        fs::write(
            root.join("browser-profile/Cache/detached"),
            vec![b'd'; 1024],
        )?;
        {
            let mut fut = std::pin::pin!(cleanup_hub_storage(&state, &admin.id));
            assert!(futures_util::poll!(&mut fut).is_pending());
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            state.detached_tasks.wait_empty(),
        )
        .await?;
        assert!(!root.join("browser-profile/Cache/detached").exists());
        assert!(root.join("secrets/keep.key").exists());

        // 停机标志置位后，cleanup_hub_storage 必须立刻拒绝且不再删除文件。
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(true);
        let stopping = Arc::new(AppState {
            sessions: Arc::clone(&state.sessions),
            fs: Arc::clone(&state.fs),
            git: Arc::clone(&state.git),
            web_preview: state.web_preview.clone(),
            web_proxy: state.web_proxy.clone(),
            bg_tasks: Arc::clone(&state.bg_tasks),
            bg_mcp: Arc::clone(&state.bg_mcp),
            ephemeral_tx: state.ephemeral_tx.clone(),
            providers: Arc::clone(&state.providers),
            auth: Arc::clone(&state.auth),
            store: Arc::clone(&state.store),
            settings: crate::gateway::settings::SettingsService::load(
                Arc::clone(&state.store),
                "test".into(),
            )
            .await?,
            discovery: crate::gateway::Discovery::new(crate::gateway::DiscoveryMeta {
                path: root.join("server.json"),
                ws_url: "ws://127.0.0.1:0".into(),
                listen_addr: "127.0.0.1:0".into(),
                node_id: state.meta.node_id.clone(),
                pub_key: String::new(),
                pid: std::process::id(),
                version: state.meta.version.clone(),
                embedded: false,
            }),
            meta: crate::gateway::ServerMeta {
                node_id: state.meta.node_id.clone(),
                version: state.meta.version.clone(),
                platform: state.meta.platform.clone(),
                data_dir: state.meta.data_dir.clone(),
                log_path: state.meta.log_path.clone(),
            },
            listen_addr: state.listen_addr.clone(),
            stop_request: Arc::clone(&state.stop_request),
            pre_hello_conns: Arc::clone(&state.pre_hello_conns),
            unauth_conns: Arc::clone(&state.unauth_conns),
            shutdown_rx: stop_rx,
            idempotency: Arc::clone(&state.idempotency),
            detached_tasks: Arc::clone(&state.detached_tasks),
            archive_locks: crate::util::KeyedLocks::default(),
            focus: crate::gateway::focus::FocusRegistry::default(),
            desktop_browser_conn: std::sync::Mutex::new(None),
            visible_latest_cache: tokio::sync::Mutex::new(None),
            lan_addrs: crate::gateway::LanAddrsSnapshot::default(),
            on_session_unarchived: None,
        });
        drop(stop_tx);
        fs::create_dir_all(root.join("browser-output/s3"))?;
        fs::write(root.join("browser-output/s3/stay.png"), b"stay")?;
        let stop_err = cleanup_hub_storage(&stopping, &admin.id)
            .await
            .err()
            .ok_or("停机期间必须拒绝执行存储清理")?;
        assert_eq!(stop_err.code, ErrorCode::Disconnected);
        assert_eq!(
            get_hub_storage(&stopping).await.err().map(|e| e.code),
            Some(ErrorCode::Disconnected)
        );
        assert!(root.join("browser-output/s3/stay.png").exists());
        Ok(())
    }
}
