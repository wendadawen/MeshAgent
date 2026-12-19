//! `ProviderRegistry` 磁盘冷启缓存：将最近有效模型与额度快照原子写入 `runtime/provider-cache.json`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mesh_protocol::{ProviderInfo, ProviderKind, ProviderQuota};
use serde_json::{Value, json};

use crate::traits::ProviderQuotaSnapshot;

const CACHE_SCHEMA_VERSION: u64 = 1;
const CACHE_REL_PATH: &str = "runtime/provider-cache.json";

#[derive(Clone)]
pub(crate) struct CachedProbe {
    pub at: Instant,
    pub checked_at: i64,
    pub disk_warm: bool,
    pub info: ProviderInfo,
}

#[derive(Clone)]
pub(crate) struct CachedQuota {
    pub checked_at: i64,
    pub disk_warm: bool,
    pub snapshot: ProviderQuotaSnapshot,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DiskProviderCache {
    pub providers: HashMap<ProviderKind, (i64, ProviderInfo)>,
    pub quotas: HashMap<ProviderKind, (i64, ProviderQuota)>,
}

/// 从磁盘冷启缓存加载初始内存缓存表（标记 `disk_warm = true` 与 `stale = Some(true)`）。
pub(crate) fn load_warm_caches(
    path: &Path,
    probe_ttl: Duration,
) -> (
    HashMap<ProviderKind, CachedProbe>,
    HashMap<ProviderKind, CachedQuota>,
) {
    let disk = load_disk_cache(path);
    let stale_at = Instant::now()
        .checked_sub(probe_ttl)
        .unwrap_or_else(Instant::now);
    let mut models = HashMap::new();
    for (kind, (checked_at, mut info)) in disk.providers {
        if !info.available || info.models.is_empty() {
            continue;
        }
        info.stale = Some(true);
        info.checked_at = Some(checked_at);
        models.insert(
            kind,
            CachedProbe {
                at: stale_at,
                checked_at,
                disk_warm: true,
                info,
            },
        );
    }
    let mut quotas = HashMap::new();
    for (kind, (checked_at, quota)) in disk.quotas {
        if !quota.logged_in {
            continue;
        }
        quotas.insert(
            kind,
            CachedQuota {
                checked_at,
                disk_warm: true,
                snapshot: ProviderQuotaSnapshot {
                    logged_in: true,
                    plan_label: quota.plan_label,
                    buckets: quota.buckets,
                    checked_at: Some(checked_at),
                    stale: Some(true),
                    transient_failure: false,
                    confirmed_logged_out: false,
                },
            },
        );
    }
    (models, quotas)
}

/// 将内存中的有效模型与额度缓存转换为待落盘结构（仅保留可用且非空的模型与已登录额度）。
pub(crate) fn build_disk_cache(
    models: &HashMap<ProviderKind, CachedProbe>,
    quotas: &HashMap<ProviderKind, CachedQuota>,
) -> DiskProviderCache {
    let providers = models
        .iter()
        .filter(|(_, entry)| entry.info.available && !entry.info.models.is_empty())
        .map(|(kind, entry)| {
            let mut info = entry.info.clone();
            info.stale = None;
            info.checked_at = Some(entry.checked_at);
            (*kind, (entry.checked_at, info))
        })
        .collect();
    let quotas = quotas
        .iter()
        .filter(|(_, entry)| entry.snapshot.logged_in)
        .map(|(kind, entry)| {
            (
                *kind,
                (
                    entry.checked_at,
                    ProviderQuota {
                        provider: *kind,
                        logged_in: true,
                        plan_label: entry.snapshot.plan_label.clone(),
                        buckets: entry.snapshot.buckets.clone(),
                        checked_at: Some(entry.checked_at),
                        stale: None,
                    },
                ),
            )
        })
        .collect();
    DiskProviderCache { providers, quotas }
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
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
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
