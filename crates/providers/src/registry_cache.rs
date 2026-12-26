//! `ProviderRegistry` 磁盘冷启缓存：将最近有效模型与额度快照原子写入 `runtime/provider-cache.json`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use mesh_protocol::{ProviderInfo, ProviderKind, ProviderQuota};
use serde_json::{Value, json};

use crate::traits::ProviderQuotaSnapshot;

const CACHE_SCHEMA_VERSION: u64 = 1;
const CACHE_REL_PATH: &str = "runtime/provider-cache.json";

#[derive(Clone)]
pub(crate) struct CachedProbe {
    /// 进程内最近一次成功探测的时刻；`None` 表示来自磁盘冷启缓存、尚未在本进程刷新。
    pub at: Option<Instant>,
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
) -> (
    HashMap<ProviderKind, CachedProbe>,
    HashMap<ProviderKind, CachedQuota>,
) {
    let disk = load_disk_cache(path);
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
                at: None,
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

const MAX_CACHE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_CLOCK_SKEW_MS: i64 = 5 * 60 * 1000;

#[cfg(unix)]
fn unix_safe_read_flags() -> i32 {
    let mut flags = 0;
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    {
        flags |= 0x0100 | 0x0004; // O_NOFOLLOW | O_NONBLOCK
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "riscv32",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "s390x"
        )
    ))]
    {
        flags |= 0o400_000 | 0o4000; // O_NOFOLLOW | O_NONBLOCK
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )
    ))]
    {
        flags |= 0o100_000 | 0o4000; // O_NOFOLLOW | O_NONBLOCK
    }
    flags
}

/// 以非阻塞且不跟随软链的方式安全读取普通缓存文件，防止软链 FIFO 挂死启动流程。
fn read_regular_cache_file(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_CACHE_BYTES {
        return None;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = unix_safe_read_flags();
        if flags != 0 {
            opts.custom_flags(flags);
        }
    }
    let mut file = opts.open(path).ok()?;
    let opened_meta = file.metadata().ok()?;
    if !opened_meta.is_file() || opened_meta.len() > MAX_CACHE_BYTES {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // 拒绝硬链接到外部文件的缓存与组/其他用户可写的不安全缓存文件。
        if opened_meta.nlink() != 1 || (opened_meta.permissions().mode() & 0o022) != 0 {
            return None;
        }
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_CACHE_BYTES).then_some(bytes)
}

/// 容错加载磁盘缓存：缺失、版本不匹配、软链、硬链、不安全权限、非普通文件（如 FIFO）或脏数据时安静返回有效子集，不阻断服务启动。
pub(crate) fn load_disk_cache(path: &Path) -> DiskProviderCache {
    if reject_symlink_dir(path.parent()).is_err() || reject_symlink_target(path).is_err() {
        return DiskProviderCache::default();
    }
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && let Ok(meta) = std::fs::symlink_metadata(parent)
    {
        use std::os::unix::fs::PermissionsExt;
        if (meta.permissions().mode() & 0o022) != 0 {
            return DiskProviderCache::default();
        }
    }
    let Some(bytes) = read_regular_cache_file(path) else {
        return DiskProviderCache::default();
    };
    let Ok(root) = serde_json::from_slice::<Value>(&bytes) else {
        return DiskProviderCache::default();
    };
    if root.get("schema_version").and_then(Value::as_u64) != Some(CACHE_SCHEMA_VERSION) {
        return DiskProviderCache::default();
    }
    let now_ms = crate::quota::now_epoch_ms();
    let max_checked_at = now_ms.saturating_add(MAX_CLOCK_SKEW_MS);
    let mut cache = DiskProviderCache::default();
    if let Some(items) = root.get("providers").and_then(Value::as_array) {
        for item in items {
            let Some(checked_at) = item
                .get("checked_at")
                .and_then(Value::as_i64)
                .filter(|&ts| ts >= 0 && ts <= max_checked_at)
            else {
                continue;
            };
            let Some(info_val) = item.get("info") else {
                continue;
            };
            if let Ok(mut info) = serde_json::from_value::<ProviderInfo>(info_val.clone()) {
                let mut seen_ids = std::collections::HashSet::new();
                info.models.retain_mut(|m| {
                    let trimmed = m.id.trim().to_owned();
                    if trimmed.is_empty() || !seen_ids.insert(trimmed.clone()) {
                        return false;
                    }
                    m.id = trimmed;
                    true
                });
                if info.available && !info.models.is_empty() {
                    cache.providers.insert(info.kind, (checked_at, info));
                }
            }
        }
    }
    if let Some(items) = root.get("quotas").and_then(Value::as_array) {
        for item in items {
            let Some(checked_at) = item
                .get("checked_at")
                .and_then(Value::as_i64)
                .filter(|&ts| ts >= 0 && ts <= max_checked_at)
            else {
                continue;
            };
            let Some(quota_val) = item.get("quota") else {
                continue;
            };
            let mut sanitized = quota_val.clone();
            if let Some(buckets) = sanitized.get_mut("buckets").and_then(Value::as_array_mut) {
                buckets.retain(|bucket| {
                    bucket
                        .get("remaining_percent")
                        .and_then(Value::as_u64)
                        .is_none_or(|p| p <= 100)
                });
            }
            if let Ok(mut quota) = serde_json::from_value::<ProviderQuota>(sanitized) {
                quota.buckets.retain(|b| {
                    b.remaining_percent.is_none_or(|p| p <= 100)
                        && b.resets_at
                            .is_none_or(|ts| ts > now_ms && ts <= crate::quota::MAX_JS_EPOCH_MS)
                });
                if quota.logged_in {
                    cache.quotas.insert(quota.provider, (checked_at, quota));
                }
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
    ensure_private_cache_dir(parent)?;
    reject_symlink_target(path)?;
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
        drop(file);
        reject_symlink_target(path)?;
        replace_file(&tmp_path, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

fn reject_symlink_dir(parent: Option<&Path>) -> std::io::Result<()> {
    let Some(parent) = parent else {
        return Ok(());
    };
    // 校验全部已存在祖先目录（仅跳过根路径与 macOS 系统根级只读符号链接 `/var` `/tmp` `/etc`），
    // 防止更深层祖先软链在 create_dir_all 时越界写盘。
    for candidate in parent.ancestors() {
        if candidate.as_os_str().is_empty() || candidate == Path::new("/") {
            continue;
        }
        #[cfg(target_os = "macos")]
        if matches!(candidate.to_str(), Some("/var" | "/tmp" | "/etc")) {
            continue;
        }
        match std::fs::symlink_metadata(candidate) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "缓存目录不能为符号链接",
                ));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "缓存目录路径不是目录",
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn reject_symlink_target(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "缓存目标文件不能为符号链接",
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// 创建并校验私密缓存目录：拒绝软链越界，Unix 下强制 `0o700` 权限。
fn ensure_private_cache_dir(parent: &Path) -> std::io::Result<()> {
    reject_symlink_dir(Some(parent))?;
    if let Some(grandparent) = parent.parent()
        && !grandparent.as_os_str().is_empty()
        && matches!(
            std::fs::symlink_metadata(grandparent),
            Err(ref err) if err.kind() == std::io::ErrorKind::NotFound
        )
    {
        std::fs::create_dir_all(grandparent)?;
    }
    match std::fs::symlink_metadata(parent) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "缓存目录不能为符号链接",
            ));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "缓存目录路径不是目录",
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            if let Err(create_err) = builder.create(parent)
                && create_err.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(create_err);
            }
        }
        Err(err) => return Err(err),
    }
    let meta = std::fs::symlink_metadata(parent)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "缓存目录不能为符号链接或非目录",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if (meta.permissions().mode() & 0o777) != 0o700 {
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// 跨平台替换目标缓存文件：Unix 直接原子 `rename`；Windows 目标已存在普通文件时备份替换，失败回滚不丢旧缓存。
fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        std::fs::rename(src, dst)
    }
    #[cfg(windows)]
    {
        match std::fs::rename(src, dst) {
            Ok(()) => Ok(()),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
                ) && dst.is_file() =>
            {
                let Some(parent) = dst.parent() else {
                    return Err(err);
                };
                let bak = parent.join(format!(
                    ".provider-cache.{}.{}.bak",
                    std::process::id(),
                    uuid::Uuid::new_v4()
                ));
                if std::fs::rename(dst, &bak).is_ok() {
                    match std::fs::rename(src, dst) {
                        Ok(()) => {
                            let _ = std::fs::remove_file(&bak);
                            Ok(())
                        }
                        Err(replace_err) => {
                            let _ = std::fs::rename(&bak, dst);
                            Err(replace_err)
                        }
                    }
                } else {
                    std::fs::remove_file(dst)?;
                    std::fs::rename(src, dst)
                }
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(all(test, unix))]
#[path = "registry_cache_tests.rs"]
mod tests;
