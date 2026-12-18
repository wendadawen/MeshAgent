//! `ProviderRegistry` 磁盘冷启缓存：将最近有效模型与额度快照原子写入 `runtime/provider-cache.json`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use mesh_protocol::{ProviderInfo, ProviderKind, ProviderQuota};
use serde_json::{Value, json};

const CACHE_SCHEMA_VERSION: u64 = 1;
const CACHE_REL_PATH: &str = "runtime/provider-cache.json";

#[derive(Debug, Clone, Default)]
pub(crate) struct DiskProviderCache {
    pub providers: HashMap<ProviderKind, (i64, ProviderInfo)>,
    pub quotas: HashMap<ProviderKind, (i64, ProviderQuota)>,
}

/// 根据 Hub 数据目录拼装缓存文件路径。
pub(crate) fn cache_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CACHE_REL_PATH)
}

/// 容错加载磁盘缓存：缺失、版本不匹配或 JSON 损坏时安静返回空缓存，不阻断服务启动。
pub(crate) fn load_disk_cache(path: &Path) -> DiskProviderCache {
    let Ok(bytes) = std::fs::read(path) else {
        return DiskProviderCache::default();
    };
    let Ok(root) = serde_json::from_slice::<Value>(&bytes) else {
        return DiskProviderCache::default();
    };
    if root.get("schema_version").and_then(Value::as_u64) != Some(CACHE_SCHEMA_VERSION) {
        return DiskProviderCache::default();
    }
    let mut cache = DiskProviderCache::default();
    if let Some(items) = root.get("providers").and_then(Value::as_array) {
        for item in items {
            let Some(checked_at) = item.get("checked_at").and_then(Value::as_i64) else {
                continue;
            };
            let Some(info_val) = item.get("info") else {
                continue;
            };
            if let Ok(info) = serde_json::from_value::<ProviderInfo>(info_val.clone()) {
                cache.providers.insert(info.kind, (checked_at, info));
            }
        }
    }
    if let Some(items) = root.get("quotas").and_then(Value::as_array) {
        for item in items {
            let Some(checked_at) = item.get("checked_at").and_then(Value::as_i64) else {
                continue;
            };
            let Some(quota_val) = item.get("quota") else {
                continue;
            };
            if let Ok(quota) = serde_json::from_value::<ProviderQuota>(quota_val.clone()) {
                cache.quotas.insert(quota.provider, (checked_at, quota));
            }
        }
    }
    cache
}

/// 原子写入磁盘缓存（临时文件 -> `sync_all` -> `rename`），防止进程崩溃留下半截 JSON。
pub(crate) fn write_disk_cache_atomic(
    path: &Path,
    cache: &DiskProviderCache,
) -> Result<(), std::io::Error> {
    let providers: Vec<Value> = cache
        .providers
        .values()
        .map(|(checked_at, info)| json!({ "checked_at": checked_at, "info": info }))
        .collect();
    let quotas: Vec<Value> = cache
        .quotas
        .values()
        .map(|(checked_at, quota)| json!({ "checked_at": checked_at, "quota": quota }))
        .collect();
    let payload = serde_json::to_vec(&json!({
        "schema_version": CACHE_SCHEMA_VERSION,
        "providers": providers,
        "quotas": quotas,
    }))
    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;

    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "缓存路径缺少父目录")
    })?;
    std::fs::create_dir_all(parent)?;
    let tmp_name = format!(
        ".provider-cache.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    );
    let tmp_path = parent.join(tmp_name);
    let write_res = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        file.write_all(&payload)?;
        file.sync_all()?;
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}
