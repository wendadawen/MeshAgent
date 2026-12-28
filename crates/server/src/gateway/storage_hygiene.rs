//! Hub 数据目录存储卫生：启动静默清理过期产物与历史残留、分项占用统计及安全缓存瘦身。
//!
//! 所有目录遍历与删除均使用 `symlink_metadata` 严格跳过符号链接，
//! 严禁触碰 `mesh.db`、`secrets/`、活跃会话、`runtime/bg-tokens/` 与浏览器登录态。

use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use mesh_protocol::HubStorageStats;

/// `browser-output/` 下快照与下载产物的自动保留时长（7 天）。
const BROWSER_OUTPUT_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

/// `browser-profile/` 顶层安全可清缓存目录（严禁包含 Cookies / Local Storage / IndexedDB / Login Data / Preferences / Session Storage）。
const PROFILE_CACHE_DIRS: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "GrShaderCache",
    "ShaderCache",
];

/// `browser-profile/Partitions/<partition>/` 下安全可清缓存目录。
const PARTITION_CACHE_DIRS: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
];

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

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| !meta.file_type().is_symlink() && meta.is_dir())
        .unwrap_or(false)
}

fn is_db_file(name: &OsStr) -> bool {
    matches!(
        name.to_str(),
        Some("mesh.db" | "mesh.db-wal" | "mesh.db-shm")
    )
}

fn is_log_file(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| s == "server.log" || s.starts_with("server.log."))
}

fn is_cache_dir_name(name: &OsStr, allowlist: &[&str]) -> bool {
    name.to_str().is_some_and(|s| allowlist.contains(&s))
}

/// 仅返回非软链条目的 `(is_dir, len)`；软链或不可读取条目一律返回 `None`。
fn non_symlink_entry(path: &Path) -> Option<(bool, u64)> {
    let meta = fs::symlink_metadata(path).ok()?;
    let ft = meta.file_type();
    if ft.is_symlink() || (!ft.is_file() && !ft.is_dir()) {
        return None;
    }
    Some((ft.is_dir(), meta.len()))
}

/// 递归累加真实目录下所有普通文件体积（严格跳过软链与特殊文件）。
fn dir_size_no_follow(dir: &Path) -> u64 {
    if !is_real_dir(dir) {
        return 0;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries.flatten().fold(0u64, |acc, entry| {
        let path = entry.path();
        match non_symlink_entry(&path) {
            Some((true, _)) => acc.saturating_add(dir_size_no_follow(&path)),
            Some((false, len)) => acc.saturating_add(len),
            None => acc,
        }
    })
}

/// 统计 `Service Worker/` 目录：仅将 `CacheStorage/` 计入浏览器缓存，其余计入 `other`。
fn walk_service_worker(dir: &Path, cache_bytes: &mut u64, other_bytes: &mut u64) {
    if !is_real_dir(dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match non_symlink_entry(&path) {
            Some((false, len)) => *other_bytes = other_bytes.saturating_add(len),
            Some((true, _)) if entry.file_name() == CACHE_STORAGE_DIR => {
                *cache_bytes = cache_bytes.saturating_add(dir_size_no_follow(&path));
            }
            Some((true, _)) => {
                *other_bytes = other_bytes.saturating_add(dir_size_no_follow(&path));
            }
            None => {}
        }
    }
}

/// 统计单个浏览器 profile 或分区目录：仅白名单缓存目录计入 `cache_bytes`，其余（登录态、存储等）计入 `other_bytes`。
fn walk_profile_scope(
    dir: &Path,
    allowlist: &[&str],
    allow_partitions: bool,
    cache_bytes: &mut u64,
    other_bytes: &mut u64,
) {
    if !is_real_dir(dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some((is_dir, len)) = non_symlink_entry(&path) else {
            continue;
        };
        if !is_dir {
            *other_bytes = other_bytes.saturating_add(len);
            continue;
        }
        let name = entry.file_name();
        if is_cache_dir_name(&name, allowlist) {
            *cache_bytes = cache_bytes.saturating_add(dir_size_no_follow(&path));
        } else if name == SERVICE_WORKER_DIR {
            walk_service_worker(&path, cache_bytes, other_bytes);
        } else if allow_partitions && name == PARTITIONS_DIR {
            walk_partitions(&path, cache_bytes, other_bytes);
        } else {
            *other_bytes = other_bytes.saturating_add(dir_size_no_follow(&path));
        }
    }
}

fn walk_partitions(dir: &Path, cache_bytes: &mut u64, other_bytes: &mut u64) {
    if !is_real_dir(dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match non_symlink_entry(&path) {
            Some((false, len)) => *other_bytes = other_bytes.saturating_add(len),
            Some((true, _)) => {
                walk_profile_scope(&path, PARTITION_CACHE_DIRS, false, cache_bytes, other_bytes);
            }
            None => {}
        }
    }
}

/// 递归删除目录内普通文件与空子目录（严格跳过软链，不跟随也不触碰软链目标）。
fn remove_dir_contents_safe(dir: &Path) -> u64 {
    if !is_real_dir(dir) {
        return 0;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed: u64 = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        match non_symlink_entry(&path) {
            Some((false, _)) if fs::remove_file(&path).is_ok() => {
                removed = removed.saturating_add(1);
            }
            Some((true, _)) => {
                removed = removed.saturating_add(remove_dir_contents_safe(&path));
                let _ = fs::remove_dir(&path);
            }
            _ => {}
        }
    }
    removed
}

/// 若目标为真实目录（非软链），则安全清空并删除目录自身；若因内含软链仍非空则保留壳目录。
fn remove_dir_tree_safe(dir: &Path) -> bool {
    if !is_real_dir(dir) {
        return false;
    }
    remove_dir_contents_safe(dir);
    fs::remove_dir(dir).is_ok()
}

/// 清理 `browser-output/` 下超过 `ttl` 未修改的普通文件并回收因此变空的子目录（保留根自身，跳过软链）。
fn sweep_expired_dir(dir: &Path, now: SystemTime, ttl: Duration) -> u64 {
    if !is_real_dir(dir) {
        return 0;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed: u64 = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        if ft.is_file() {
            let expired = meta
                .modified()
                .ok()
                .and_then(|mtime| now.duration_since(mtime).ok())
                .is_some_and(|age| age >= ttl);
            if expired && fs::remove_file(&path).is_ok() {
                removed = removed.saturating_add(1);
            }
        } else if ft.is_dir() {
            removed = removed.saturating_add(sweep_expired_dir(&path, now, ttl));
            let _ = fs::remove_dir(&path);
        }
    }
    removed
}

/// 仅删除单个浏览器 profile/分区作用域内白名单缓存目录（严格跳过软链）。
fn clean_profile_scope(dir: &Path, allowlist: &[&str], allow_partitions: bool) -> u64 {
    if !is_real_dir(dir) {
        return 0;
    }
    let mut removed: u64 = 0;
    for name in allowlist {
        let target = dir.join(name);
        if is_real_dir(&target) {
            removed = removed.saturating_add(remove_dir_contents_safe(&target));
            let _ = fs::remove_dir(&target);
        }
    }
    let sw_dir = dir.join(SERVICE_WORKER_DIR);
    if is_real_dir(&sw_dir) {
        let cache_storage = sw_dir.join(CACHE_STORAGE_DIR);
        if is_real_dir(&cache_storage) {
            removed = removed.saturating_add(remove_dir_contents_safe(&cache_storage));
            let _ = fs::remove_dir(&cache_storage);
        }
    }
    if allow_partitions {
        let partitions = dir.join(PARTITIONS_DIR);
        if is_real_dir(&partitions)
            && let Ok(entries) = fs::read_dir(&partitions)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if is_real_dir(&path) {
                    removed = removed.saturating_add(clean_profile_scope(
                        &path,
                        PARTITION_CACHE_DIRS,
                        false,
                    ));
                }
            }
        }
    }
    removed
}

/// Hub 启动数据目录自动卫生清理（零配置，仅在产生实际删除时记录一条 info 日志）。
pub(crate) fn startup_sweep(data_dir: &Path) -> SweepReport {
    startup_sweep_at(data_dir, SystemTime::now())
}

fn startup_sweep_at(data_dir: &Path, now: SystemTime) -> SweepReport {
    if !is_real_dir(data_dir) {
        return SweepReport::default();
    }
    let removed_output_files =
        sweep_expired_dir(&data_dir.join(BROWSER_OUTPUT_DIR), now, BROWSER_OUTPUT_TTL);
    let legacy_dir = data_dir.join(LEGACY_BG_TOKENS_DIR);
    let removed_legacy_bg_tokens = remove_dir_tree_safe(&legacy_dir);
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

/// 按分类统计 `data_dir` 真实磁盘占用（严格跳过软链，`total_bytes` 等于各分项之和）。
pub(crate) fn inspect_storage(data_dir: &Path) -> HubStorageStats {
    let mut db_bytes: u64 = 0;
    let mut browser_cache_bytes: u64 = 0;
    let mut browser_output_bytes: u64 = 0;
    let mut logs_bytes: u64 = 0;
    let mut other_bytes: u64 = 0;

    if !is_real_dir(data_dir) {
        return HubStorageStats {
            db_bytes,
            browser_cache_bytes,
            browser_output_bytes,
            logs_bytes,
            other_bytes,
            total_bytes: 0,
        };
    }

    if let Ok(entries) = fs::read_dir(data_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            if ft.is_file() {
                if is_db_file(&name) {
                    db_bytes = db_bytes.saturating_add(meta.len());
                } else if is_log_file(&name) {
                    logs_bytes = logs_bytes.saturating_add(meta.len());
                } else {
                    other_bytes = other_bytes.saturating_add(meta.len());
                }
            } else if ft.is_dir() {
                if name == BROWSER_PROFILE_DIR {
                    walk_profile_scope(
                        &path,
                        PROFILE_CACHE_DIRS,
                        true,
                        &mut browser_cache_bytes,
                        &mut other_bytes,
                    );
                } else if name == BROWSER_OUTPUT_DIR {
                    browser_output_bytes =
                        browser_output_bytes.saturating_add(dir_size_no_follow(&path));
                } else {
                    other_bytes = other_bytes.saturating_add(dir_size_no_follow(&path));
                }
            }
        }
    }

    let total_bytes = db_bytes
        .saturating_add(browser_cache_bytes)
        .saturating_add(browser_output_bytes)
        .saturating_add(logs_bytes)
        .saturating_add(other_bytes);

    HubStorageStats {
        db_bytes,
        browser_cache_bytes,
        browser_output_bytes,
        logs_bytes,
        other_bytes,
        total_bytes,
    }
}

/// 一键瘦身的文件清理步骤：删除浏览器安全缓存、清空 `browser-output/` 并移除顶层残留 `bg-tokens/`。
pub(crate) fn cleanup_files(data_dir: &Path) -> u64 {
    if !is_real_dir(data_dir) {
        return 0;
    }
    let mut removed: u64 = 0;
    let profile_dir = data_dir.join(BROWSER_PROFILE_DIR);
    removed = removed.saturating_add(clean_profile_scope(&profile_dir, PROFILE_CACHE_DIRS, true));
    let output_dir = data_dir.join(BROWSER_OUTPUT_DIR);
    if is_real_dir(&output_dir) {
        removed = removed.saturating_add(remove_dir_contents_safe(&output_dir));
    }
    let legacy_tokens = data_dir.join(LEGACY_BG_TOKENS_DIR);
    if remove_dir_tree_safe(&legacy_tokens) {
        removed = removed.saturating_add(1);
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("mesh-hygiene-{tag}-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_sized(path: &Path, len: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, vec![b'x'; len]).unwrap();
    }

    #[test]
    fn inspect_and_cleanup_preserve_browser_login_state_and_secrets() {
        let dir = TempDir::new("inspect-clean");
        let root = &dir.0;

        write_sized(&root.join("mesh.db"), 100);
        write_sized(&root.join("mesh.db-wal"), 40);
        write_sized(&root.join("mesh.db-shm"), 10);
        write_sized(&root.join("server.log"), 20);
        write_sized(&root.join("server.log.1"), 30);
        write_sized(&root.join("secrets/key.bin"), 15);
        write_sized(&root.join("runtime/bg-tokens/live.token"), 12);
        write_sized(&root.join("bg-tokens/old.token"), 18);
        write_sized(&root.join("browser-output/s1/snap.png"), 50);

        // 安全可清缓存
        let cache_paths = [
            "browser-profile/Cache/a",
            "browser-profile/Code Cache/b",
            "browser-profile/GPUCache/c",
            "browser-profile/DawnGraphiteCache/d",
            "browser-profile/DawnWebGPUCache/e",
            "browser-profile/GrShaderCache/f",
            "browser-profile/ShaderCache/g",
            "browser-profile/Service Worker/CacheStorage/h",
            "browser-profile/Partitions/p1/Cache/i",
            "browser-profile/Partitions/p1/Code Cache/j",
            "browser-profile/Partitions/p1/GPUCache/k",
            "browser-profile/Partitions/p1/DawnGraphiteCache/l",
            "browser-profile/Partitions/p1/DawnWebGPUCache/m",
            "browser-profile/Partitions/p1/Service Worker/CacheStorage/n",
        ];
        for (idx, rel) in cache_paths.iter().enumerate() {
            write_sized(&root.join(rel), 11 + idx);
        }

        // 必须保留的登录态与存储
        let preserved_paths = [
            "browser-profile/Cookies",
            "browser-profile/Local Storage/leveldb/0001",
            "browser-profile/IndexedDB/db",
            "browser-profile/Login Data",
            "browser-profile/Preferences",
            "browser-profile/Session Storage/s",
            "browser-profile/Service Worker/ScriptCache/sc",
            "browser-profile/Partitions/p1/Cookies",
        ];
        for (idx, rel) in preserved_paths.iter().enumerate() {
            write_sized(&root.join(rel), 7 + idx);
        }

        let before = inspect_storage(root);
        let expected_cache: u64 = (11..=24).sum();
        let expected_other: u64 = 15 + 12 + 18 + (7..=14).sum::<u64>();
        assert_eq!(before.db_bytes, 150);
        assert_eq!(before.logs_bytes, 50);
        assert_eq!(before.browser_output_bytes, 50);
        assert_eq!(before.browser_cache_bytes, expected_cache);
        assert_eq!(before.other_bytes, expected_other);
        assert_eq!(
            before.total_bytes,
            before.db_bytes
                + before.browser_cache_bytes
                + before.browser_output_bytes
                + before.logs_bytes
                + before.other_bytes
        );

        cleanup_files(root);
        let after = inspect_storage(root);
        assert_eq!(after.browser_cache_bytes, 0);
        assert_eq!(after.browser_output_bytes, 0);
        assert!(root.join("browser-output").is_dir());
        assert!(!root.join("bg-tokens").exists());
        assert!(root.join("runtime/bg-tokens/live.token").exists());
        assert!(root.join("secrets/key.bin").exists());
        assert!(root.join("mesh.db").exists());
        for rel in preserved_paths {
            assert!(root.join(rel).exists(), "必须保留 {rel}");
        }
    }

    #[test]
    fn startup_sweep_only_removes_expired_output_and_legacy_bg_tokens() {
        let dir = TempDir::new("sweep");
        let root = &dir.0;
        let fresh = root.join("browser-output/s1/fresh.png");
        let old = root.join("browser-output/s2/old.png");
        let empty_dir = root.join("browser-output/empty");
        write_sized(&fresh, 10);
        write_sized(&old, 10);
        fs::create_dir_all(&empty_dir).unwrap();
        write_sized(&root.join("bg-tokens/stale.token"), 10);
        write_sized(&root.join("runtime/bg-tokens/active.token"), 10);
        write_sized(&root.join("mesh.db"), 10);
        write_sized(&root.join("secrets/s.key"), 10);

        // 将当前时间推进 8 天，再把 fresh 文件的 mtime 视为 8 天前之后的“未来”，模拟仅 old 过期。
        let now = SystemTime::now() + Duration::from_secs(8 * 24 * 3600);
        let fresh_file = fs::OpenOptions::new().write(true).open(&fresh).unwrap();
        fresh_file
            .set_modified(now - Duration::from_secs(60))
            .unwrap();

        let report = startup_sweep_at(root, now);
        assert_eq!(report.removed_output_files, 1);
        assert!(report.removed_legacy_bg_tokens);
        assert!(!old.exists());
        assert!(!root.join("browser-output/s2").exists());
        assert!(!empty_dir.exists());
        assert!(fresh.exists());
        assert!(root.join("browser-output").is_dir());
        assert!(!root.join("bg-tokens").exists());
        assert!(root.join("runtime/bg-tokens/active.token").exists());
        assert!(root.join("mesh.db").exists());
        assert!(root.join("secrets/s.key").exists());
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlinks_during_inspect_sweep_and_cleanup() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("symlinks");
        let outside = TempDir::new("outside");
        let root = &dir.0;
        let victim = outside.0.join("secret.dat");
        write_sized(&victim, 999);

        fs::create_dir_all(root.join("browser-profile")).unwrap();
        fs::create_dir_all(root.join("browser-output")).unwrap();
        symlink(&outside.0, root.join("browser-profile/Cache")).unwrap();
        symlink(&outside.0, root.join("bg-tokens")).unwrap();
        symlink(&victim, root.join("browser-output/link.png")).unwrap();

        let stats = inspect_storage(root);
        assert_eq!(stats.total_bytes, 0);

        let report = startup_sweep_at(root, SystemTime::now() + Duration::from_secs(30 * 86_400));
        assert_eq!(report.removed_output_files, 0);
        assert!(!report.removed_legacy_bg_tokens);

        cleanup_files(root);
        assert!(victim.exists());
        assert_eq!(fs::metadata(&victim).unwrap().len(), 999);
        assert!(
            root.join("bg-tokens")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
}
