//! Hub 数据目录存储卫生：启动静默清理过期产物与历史残留、分项占用统计及安全缓存瘦身。
//!
//! 所有目录遍历与删除均使用 `symlink_metadata` 严格跳过符号链接，
//! 严禁触碰 `mesh.db`、`secrets/`、活跃会话、`runtime/bg-tokens/` 与浏览器登录态。

use std::collections::HashSet;
use std::fs::{self, DirEntry, Metadata};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use mesh_protocol::HubStorageStats;

const BROWSER_OUTPUT_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const PROFILE_CACHE_DIRS: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "GrShaderCache",
    "ShaderCache",
];
const PARTITION_CACHE_DIRS: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
];
/// Electron `userData/Partitions/` 下实际持久化分区目录名（兼容带/不带 `persist:` 前缀）。
const ELECTRON_PARTITIONS: &[&str] = &["meshagent-browser", "persist:meshagent-browser"];
const SERVICE_WORKER_DIR: &str = "Service Worker";
const CACHE_STORAGE_DIR: &str = "CacheStorage";
const BROWSER_PROFILE_DIR: &str = "browser-profile";
const BROWSER_OUTPUT_DIR: &str = "browser-output";
const LEGACY_BG_TOKENS_DIR: &str = "bg-tokens";
const PARTITIONS_DIR: &str = "Partitions";

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SweepReport {
    pub removed_output_files: u64,
    pub removed_legacy_bg_tokens: bool,
}

fn is_real_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
}

#[cfg(target_os = "macos")]
fn is_os_root_alias(p: &Path) -> bool {
    let expected = match p.to_str() {
        Some("/tmp") => "/private/tmp",
        Some("/var") => "/private/var",
        Some("/etc") => "/private/etc",
        _ => return false,
    };
    fs::read_link(p).is_ok_and(|t| t == Path::new(expected) || t == Path::new(&expected[1..]))
}

#[cfg(not(target_os = "macos"))]
fn is_os_root_alias(_: &Path) -> bool {
    false
}

/// 拒绝相对路径与 `..`，按 `components()` 逐级拼接（不含尾随 `/`）并对含末级在内每一级做 `symlink_metadata` 校验。
fn is_safe_root_dir(dir: &Path) -> bool {
    use std::path::Component;
    if !dir.is_absolute() {
        return false;
    }
    let mut cur = PathBuf::new();
    for comp in dir.components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => return false,
            Component::Normal(seg) => {
                cur.push(seg);
                let Ok(m) = fs::symlink_metadata(&cur) else {
                    return false;
                };
                let ok = if m.file_type().is_symlink() {
                    is_os_root_alias(&cur) && cur.is_dir()
                } else {
                    m.is_dir()
                };
                if !ok {
                    return false;
                }
            }
        }
    }
    cur.is_dir()
}

fn canon_or_self(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn real_entries(dir: &Path) -> impl Iterator<Item = (DirEntry, PathBuf, Metadata)> {
    let it = is_real_dir(dir).then(|| fs::read_dir(dir).ok()).flatten();
    it.into_iter().flatten().flatten().filter_map(|e| {
        let p = e.path();
        let m = fs::symlink_metadata(&p).ok()?;
        let ft = m.file_type();
        (!ft.is_symlink() && (ft.is_file() || ft.is_dir())).then_some((e, p, m))
    })
}

fn is_expired(m: &Metadata, now: SystemTime, ttl: Duration) -> bool {
    m.modified()
        .ok()
        .and_then(|t| now.duration_since(t).ok())
        .is_some_and(|age| age >= ttl)
}

fn dir_size(dir: &Path, cancel: &(dyn Fn() -> bool + Sync)) -> u64 {
    if cancel() {
        return 0;
    }
    let mut acc = 0u64;
    for (_, p, m) in real_entries(dir) {
        if cancel() {
            break;
        }
        acc = acc.saturating_add(if m.is_dir() {
            dir_size(&p, cancel)
        } else {
            m.len()
        });
    }
    acc
}

fn walk_scope(
    dir: &Path,
    allow: &[&str],
    parts: bool,
    cache: &mut u64,
    other: &mut u64,
    cancel: &(dyn Fn() -> bool + Sync),
) {
    if cancel() {
        return;
    }
    for (e, p, m) in real_entries(dir) {
        if cancel() {
            return;
        }
        if !m.is_dir() {
            *other = other.saturating_add(m.len());
            continue;
        }
        let name = e.file_name();
        if name.to_str().is_some_and(|s| allow.contains(&s)) {
            *cache = cache.saturating_add(dir_size(&p, cancel));
        } else if name == SERVICE_WORKER_DIR {
            for (sw, sp, sm) in real_entries(&p) {
                if cancel() {
                    return;
                }
                let sz = if sm.is_dir() {
                    dir_size(&sp, cancel)
                } else {
                    sm.len()
                };
                let dst = if sm.is_dir() && sw.file_name() == CACHE_STORAGE_DIR {
                    &mut *cache
                } else {
                    &mut *other
                };
                *dst = dst.saturating_add(sz);
            }
        } else if parts && name == PARTITIONS_DIR {
            for (_, pp, pm) in real_entries(&p) {
                if cancel() {
                    return;
                }
                if pm.is_dir() {
                    walk_scope(&pp, PARTITION_CACHE_DIRS, false, cache, other, cancel);
                } else {
                    *other = other.saturating_add(pm.len());
                }
            }
        } else {
            *other = other.saturating_add(dir_size(&p, cancel));
        }
    }
}

/// 递归删除真实目录下文件；`ttl` 为 `Some((now, dur))` 时仅删除过期文件并回收空目录；收到取消时立即停止。
fn prune_dir(
    dir: &Path,
    ttl: Option<(SystemTime, Duration)>,
    cancel: &(dyn Fn() -> bool + Sync),
) -> (bool, u64) {
    if cancel() || !is_real_dir(dir) {
        return (false, 0);
    }
    let mut n = 0u64;
    for (_, p, m) in real_entries(dir) {
        if cancel() {
            return (false, n);
        }
        let k = if m.is_dir() {
            prune_dir(&p, ttl, cancel).1
        } else if ttl.is_none_or(|(now, dur)| is_expired(&m, now, dur)) {
            u64::from(fs::remove_file(&p).is_ok())
        } else {
            0
        };
        n = n.saturating_add(k);
    }
    if cancel() {
        return (false, n);
    }
    (fs::remove_dir(dir).is_ok(), n)
}

fn clean_scope(dir: &Path, allow: &[&str], parts: bool, cancel: &(dyn Fn() -> bool + Sync)) -> u64 {
    if cancel() || !is_real_dir(dir) {
        return 0;
    }
    let mut n = 0u64;
    for k in allow {
        if cancel() {
            return n;
        }
        n = n.saturating_add(prune_dir(&dir.join(k), None, cancel).1);
    }
    if cancel() {
        return n;
    }
    let sw_dir = dir.join(SERVICE_WORKER_DIR);
    if is_real_dir(&sw_dir) {
        n = n.saturating_add(prune_dir(&sw_dir.join(CACHE_STORAGE_DIR), None, cancel).1);
    }
    if parts && !cancel() {
        for (_, pp, pm) in real_entries(&dir.join(PARTITIONS_DIR)) {
            if cancel() {
                break;
            }
            if pm.is_dir() {
                n = n.saturating_add(clean_scope(&pp, PARTITION_CACHE_DIRS, false, cancel));
            }
        }
    }
    n
}

#[cfg(not(test))]
fn env_dir(key: &str) -> Option<PathBuf> {
    let raw = std::env::var_os(key)?;
    let trimmed = raw.to_str()?.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

#[cfg(all(not(test), target_os = "macos"))]
fn platform_user_data() -> Option<PathBuf> {
    crate::util::home_dir().map(|h| h.join("Library/Application Support/MeshAgent"))
}

#[cfg(all(not(test), unix, not(target_os = "macos")))]
fn platform_user_data() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|r| !r.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| crate::util::home_dir().map(|h| h.join(".config")))
        .map(|b| b.join("MeshAgent"))
}

#[cfg(all(not(test), target_os = "windows"))]
fn platform_user_data() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .filter(|r| !r.is_empty())
        .map(PathBuf::from)
        .or_else(|| crate::util::home_dir().map(|h| h.join("AppData").join("Roaming")))
        .map(|b| b.join("MeshAgent"))
}

/// 解析真实 Electron `userData/Partitions/` 浏览器分区目录（拒 `..` 与祖先软链、去重并避开遗留 `browser-profile/`）。
fn resolve_electron_partitions(
    data_dir: &Path,
    env: Option<&Path>,
    default: Option<&Path>,
) -> Vec<PathBuf> {
    let Some(user_data) = env.or(default) else {
        return Vec::new();
    };
    let root = user_data.join(PARTITIONS_DIR);
    if !is_safe_root_dir(user_data) || !is_real_dir(&root) {
        return Vec::new();
    }
    let legacy = is_safe_root_dir(data_dir)
        .then(|| fs::canonicalize(data_dir.join(BROWSER_PROFILE_DIR).join(PARTITIONS_DIR)).ok())
        .flatten();
    let mut seen = HashSet::new();
    ELECTRON_PARTITIONS
        .iter()
        .filter_map(|name| {
            let p = root.join(name);
            let c = is_real_dir(&p).then(|| canon_or_self(&p))?;
            (!legacy.as_ref().is_some_and(|lp| c.starts_with(lp)) && seen.insert(c)).then_some(p)
        })
        .collect()
}

fn host_electron_partitions(data_dir: &Path) -> Vec<PathBuf> {
    #[cfg(test)]
    {
        let _ = data_dir;
        Vec::new()
    }
    #[cfg(not(test))]
    resolve_electron_partitions(
        data_dir,
        env_dir(crate::workspace::external_files::ELECTRON_USER_DATA_ENV).as_deref(),
        platform_user_data().as_deref(),
    )
}

/// 只读查询 `mesh.db` 中未归档的活跃会话 ID；库缺失、含软链或查询失败返回 `None` 以触发保守清理。
fn read_active_sessions(data_dir: &Path) -> Option<HashSet<String>> {
    if !is_safe_root_dir(data_dir) {
        return None;
    }
    let dir = data_dir.to_path_buf();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .ok()?;
        rt.block_on(crate::storage::read_active_session_ids_readonly(&dir))
    })
    .join()
    .ok()
    .flatten()
}

/// 清理 `browser-output/`：仅删除不属于任何活跃会话的陈旧子目录；无法确认归属时保留下载。
fn clean_browser_output(
    dir: &Path,
    active: Option<&HashSet<String>>,
    expired_only: bool,
    now: SystemTime,
    cancel: &(dyn Fn() -> bool + Sync),
) -> u64 {
    if cancel() {
        return 0;
    }
    let Some(ids) = active else {
        return 0;
    };
    let mut keep = HashSet::with_capacity(ids.len().saturating_mul(2));
    for id in ids {
        keep.insert(id.clone());
        keep.insert(crate::util::sha256_hex(id.as_bytes())[..16].to_owned());
    }
    let mut acc = 0u64;
    for (e, p, m) in real_entries(dir) {
        if cancel() {
            break;
        }
        if m.is_dir() {
            if !e.file_name().to_str().is_some_and(|n| keep.contains(n)) {
                acc = acc.saturating_add(
                    prune_dir(
                        &p,
                        expired_only.then_some((now, BROWSER_OUTPUT_TTL)),
                        cancel,
                    )
                    .1,
                );
            }
        } else {
            acc = acc.saturating_add(u64::from(
                is_expired(&m, now, BROWSER_OUTPUT_TTL) && fs::remove_file(&p).is_ok(),
            ));
        }
    }
    acc
}

/// Hub 启动数据目录自动卫生清理（支持取消回调，避免停机期间继续遍历删除文件）。
pub(crate) fn startup_sweep_cancellable(
    data_dir: &Path,
    cancel: &(dyn Fn() -> bool + Sync),
) -> SweepReport {
    startup_sweep_at(data_dir, SystemTime::now(), cancel)
}

fn startup_sweep_at(
    data_dir: &Path,
    now: SystemTime,
    cancel: &(dyn Fn() -> bool + Sync),
) -> SweepReport {
    if cancel() || !is_safe_root_dir(data_dir) {
        return SweepReport::default();
    }
    let active = read_active_sessions(data_dir);
    let removed_output_files = clean_browser_output(
        &data_dir.join(BROWSER_OUTPUT_DIR),
        active.as_ref(),
        true,
        now,
        cancel,
    );
    let removed_legacy_bg_tokens = if cancel() {
        false
    } else {
        prune_dir(&data_dir.join(LEGACY_BG_TOKENS_DIR), None, cancel).0
    };
    if removed_output_files > 0 || removed_legacy_bg_tokens {
        tracing::info!(
            removed_output_files,
            removed_legacy_bg_tokens,
            "启动已完成数据目录卫生清理"
        );
    }
    SweepReport {
        removed_output_files,
        removed_legacy_bg_tokens,
    }
}

/// 按分类统计 `data_dir` 与真实 Electron 浏览器分区缓存的磁盘占用（支持取消早退）。
pub(crate) fn inspect_storage_cancellable(
    data_dir: &Path,
    cancel: &(dyn Fn() -> bool + Sync),
) -> HubStorageStats {
    if cancel() {
        return HubStorageStats {
            db_bytes: 0,
            browser_cache_bytes: 0,
            browser_output_bytes: 0,
            logs_bytes: 0,
            other_bytes: 0,
            total_bytes: 0,
        };
    }
    inspect_with_partitions(data_dir, &host_electron_partitions(data_dir), cancel)
}

fn inspect_with_partitions(
    data_dir: &Path,
    parts: &[PathBuf],
    cancel: &(dyn Fn() -> bool + Sync),
) -> HubStorageStats {
    let (mut db, mut cache, mut output, mut logs, mut other) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let part_canons: HashSet<PathBuf> = parts.iter().map(|p| canon_or_self(p)).collect();
    let mut visited = HashSet::new();
    if !cancel() && is_safe_root_dir(data_dir) {
        for (e, p, m) in real_entries(data_dir) {
            if cancel() {
                break;
            }
            let name = e.file_name();
            if !m.is_dir() {
                let dst = match name.to_str() {
                    Some("mesh.db" | "mesh.db-wal" | "mesh.db-shm") => &mut db,
                    Some(s) if s == "server.log" || s.starts_with("server.log.") => &mut logs,
                    _ => &mut other,
                };
                *dst = dst.saturating_add(m.len());
            } else if name == BROWSER_PROFILE_DIR {
                walk_scope(&p, PROFILE_CACHE_DIRS, true, &mut cache, &mut other, cancel);
            } else if name == BROWSER_OUTPUT_DIR {
                output = output.saturating_add(dir_size(&p, cancel));
            } else if name == PARTITIONS_DIR && !part_canons.is_empty() {
                for (_, sp, sm) in real_entries(&p) {
                    if cancel() {
                        break;
                    }
                    let c = canon_or_self(&sp);
                    if sm.is_dir() && part_canons.contains(&c) {
                        visited.insert(c);
                        walk_scope(
                            &sp,
                            PARTITION_CACHE_DIRS,
                            false,
                            &mut cache,
                            &mut other,
                            cancel,
                        );
                    } else {
                        let sz = if sm.is_dir() {
                            dir_size(&sp, cancel)
                        } else {
                            sm.len()
                        };
                        other = other.saturating_add(sz);
                    }
                }
            } else {
                other = other.saturating_add(dir_size(&p, cancel));
            }
        }
    }
    for part in parts {
        if cancel() {
            break;
        }
        if visited.insert(canon_or_self(part)) {
            let mut ignored = 0u64;
            walk_scope(
                part,
                PARTITION_CACHE_DIRS,
                false,
                &mut cache,
                &mut ignored,
                cancel,
            );
        }
    }
    let total = [db, cache, output, logs, other]
        .into_iter()
        .fold(0, u64::saturating_add);
    HubStorageStats {
        db_bytes: db,
        browser_cache_bytes: cache,
        browser_output_bytes: output,
        logs_bytes: logs,
        other_bytes: other,
        total_bytes: total,
    }
}

/// 一键瘦身的文件清理步骤：支持取消早退，防止停机超时后仍继续删除文件。
pub(crate) fn cleanup_files_cancellable(
    data_dir: &Path,
    cancel: &(dyn Fn() -> bool + Sync),
) -> u64 {
    if cancel() {
        return 0;
    }
    let parts = host_electron_partitions(data_dir);
    if cancel() {
        return 0;
    }
    let active = read_active_sessions(data_dir);
    if cancel() {
        return 0;
    }
    cleanup_with_options(data_dir, &parts, active.as_ref(), SystemTime::now(), cancel)
}

fn cleanup_with_options(
    d: &Path,
    parts: &[PathBuf],
    active: Option<&HashSet<String>>,
    now: SystemTime,
    cancel: &(dyn Fn() -> bool + Sync),
) -> u64 {
    if cancel() || !is_safe_root_dir(d) {
        return 0;
    }
    let mut n = clean_scope(
        &d.join(BROWSER_PROFILE_DIR),
        PROFILE_CACHE_DIRS,
        true,
        cancel,
    );
    for p in parts {
        if cancel() {
            return n;
        }
        n = n.saturating_add(clean_scope(p, PARTITION_CACHE_DIRS, false, cancel));
    }
    let out = clean_browser_output(&d.join(BROWSER_OUTPUT_DIR), active, false, now, cancel);
    let bg = if cancel() {
        0
    } else {
        u64::from(prune_dir(&d.join(LEGACY_BG_TOKENS_DIR), None, cancel).0)
    };
    n.saturating_add(out).saturating_add(bg)
}

#[cfg(test)]
#[path = "storage_hygiene_tests.rs"]
mod tests;
