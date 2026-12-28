//! Hub 数据目录存储占用查询与一键瘦身 RPC 处理函数（由 `router/mod.rs` 穷尽分派）。

use std::path::PathBuf;
use std::sync::LazyLock;

use mesh_protocol::{ErrorCode, ErrorPayload, HubStorageCleanupResult, Reply};

use crate::gateway::{AppState, storage_hygiene};

/// 串行化一键瘦身流程，防止并发清理与 SQLite `VACUUM` 互相竞争。
static CLEANUP_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

pub(super) async fn get_hub_storage(state: &AppState) -> Result<Reply, ErrorPayload> {
    let dir = PathBuf::from(&state.meta.data_dir);
    let stats = tokio::task::spawn_blocking(move || storage_hygiene::inspect_storage(&dir))
        .await
        .map_err(|err| {
            tracing::error!("统计 Hub 存储占用任务异常中断: {err}");
            ErrorPayload::new(ErrorCode::Storage, "统计存储占用失败")
        })?;
    Ok(Reply::HubStorage(stats))
}

pub(super) async fn cleanup_hub_storage(state: &AppState) -> Result<Reply, ErrorPayload> {
    let _guard = CLEANUP_LOCK.lock().await;
    let dir = PathBuf::from(&state.meta.data_dir);

    let inspect_dir = dir.clone();
    let before =
        tokio::task::spawn_blocking(move || storage_hygiene::inspect_storage(&inspect_dir))
            .await
            .map_err(|err| {
                tracing::error!("清理前统计 Hub 存储占用异常中断: {err}");
                ErrorPayload::new(ErrorCode::Storage, "统计存储占用失败")
            })?;

    let clean_dir = dir.clone();
    let _removed_files =
        tokio::task::spawn_blocking(move || storage_hygiene::cleanup_files(&clean_dir))
            .await
            .map_err(|err| {
                tracing::error!("清理 Hub 缓存与快照异常中断: {err}");
                ErrorPayload::new(ErrorCode::Storage, "清理缓存文件失败")
            })?;

    let purged_zombie_sessions = state
        .store
        .purge_invalid_provider_sessions()
        .await
        .map_err(|err| ErrorPayload::new(ErrorCode::Storage, err.to_string()))?;

    state
        .store
        .compact()
        .await
        .map_err(|err| ErrorPayload::new(ErrorCode::Storage, err.to_string()))?;

    let storage = tokio::task::spawn_blocking(move || storage_hygiene::inspect_storage(&dir))
        .await
        .map_err(|err| {
            tracing::error!("清理后统计 Hub 存储占用异常中断: {err}");
            ErrorPayload::new(ErrorCode::Storage, "统计存储占用失败")
        })?;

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

        let Reply::HubStorageCleanup(result) = cleanup_hub_storage(&state)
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
        Ok(())
    }
}
