//! 仅为当前子进程补齐桌面 Hub 常缺少的工具目录。不读取登录脚本，不修改父进程的环境。
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const SEARCH_PATH_CACHE_TTL: Duration = Duration::from_secs(60);

struct CachedPath {
    key: (bool, Option<OsString>, Option<OsString>),
    value: Option<OsString>,
    at: Instant,
}

/// Agent 保持原来的查找顺序：本地 CLI 入口优先，再看已有 PATH。
pub fn agent_search_path() -> Option<OsString> {
    search_path(true)
}

/// 后台命令和外部工具保留原有 PATH 的优先级，补充缺少的安装目录。
pub fn tool_search_path() -> Option<OsString> {
    search_path(false)
}

fn current_home() -> Option<OsString> {
    #[cfg(windows)]
    let fallback = std::env::var_os("USERPROFILE");
    #[cfg(not(windows))]
    let fallback = None;
    resolve_home_env(std::env::var_os("HOME"), fallback)
}

fn resolve_home_env(home: Option<OsString>, userprofile: Option<OsString>) -> Option<OsString> {
    home.filter(|v| !v.is_empty())
        .or_else(|| userprofile.filter(|v| !v.is_empty()))
}

fn search_path(prefer_local: bool) -> Option<OsString> {
    static CACHE: OnceLock<Mutex<Vec<CachedPath>>> = OnceLock::new();
    let home = current_home();
    let base = std::env::var_os("PATH");
    let key = (prefer_local, base.clone(), home.clone());
    let now = Instant::now();
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(guard) = cache.lock()
        && let Some(hit) = guard
            .iter()
            .find(|e| e.key == key && now.saturating_duration_since(e.at) < SEARCH_PATH_CACHE_TTL)
    {
        return hit.value.clone();
    }
    let home_path = home.as_deref().map(PathBuf::from);
    let value = augment_path(base.as_deref(), home_path.as_deref(), prefer_local).or(base);
    if let Ok(mut guard) = cache.lock() {
        guard.retain(|e| {
            e.key != key && now.saturating_duration_since(e.at) < SEARCH_PATH_CACHE_TTL
        });
        guard.push(CachedPath {
            key,
            value: value.clone(),
            at: now,
        });
    }
    value
}

fn augment_path(base: Option<&OsStr>, home: Option<&Path>, prefer_local: bool) -> Option<OsString> {
    let mut parts = Vec::new();
    let home = home.filter(|p| p.is_absolute());
    let local = home.map(|h| h.join(".local/bin"));
    let mut add = |dir: PathBuf| {
        if !dir.as_os_str().is_empty() && !parts.contains(&dir) {
            parts.push(dir);
        }
    };
    if prefer_local && let Some(local) = &local {
        add(local.clone());
    }
    let mut added_base = false;
    if let Some(base) = base {
        for dir in std::env::split_paths(base) {
            if !dir.as_os_str().is_empty() {
                added_base = true;
                add(dir);
            }
        }
    }
    if !added_base {
        #[cfg(unix)]
        for sys in ["/usr/bin", "/bin"] {
            add(PathBuf::from(sys));
        }
    }
    if !prefer_local && let Some(local) = local.filter(|p| p.is_dir()) {
        add(local);
    }
    #[cfg(unix)]
    for sys in ["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"] {
        let dir = PathBuf::from(sys);
        if dir.is_dir() {
            add(dir);
        }
    }
    if let Some(home) = home {
        for dir in collect_extra_bin_dirs(home) {
            add(dir);
        }
    }
    if parts.is_empty() {
        None
    } else {
        std::env::join_paths(parts).ok()
    }
}

/// 收集桌面端图形启动时常缺失的 CLI 安装目录（nvm、npm、volta、fnm、cargo 等）。
fn collect_extra_bin_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for rel in [
        ".cargo/bin",
        ".bun/bin",
        ".npm-global/bin",
        ".volta/bin",
        ".fnm/current/bin",
        ".nvm/current/bin",
    ] {
        let candidate = home.join(rel);
        if candidate.is_dir() && !dirs.contains(&candidate) {
            dirs.push(candidate);
        }
    }
    if let Some(nvm_bin) = latest_nvm_node_bin(home)
        && !dirs.contains(&nvm_bin)
    {
        dirs.push(nvm_bin);
    }
    dirs
}

/// 在 `~/.nvm/versions/node/` 中选取版本号最新的 `bin` 目录，兼容 macOS 桌面端脱离 Shell 启动。
fn latest_nvm_node_bin(home: &Path) -> Option<PathBuf> {
    let root = home.join(".nvm/versions/node");
    let entries = std::fs::read_dir(root).ok()?;
    let mut versions: Vec<(Vec<u32>, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let bin = entry.path().join("bin");
            if !bin.is_dir() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let key: Vec<u32> = name
                .trim_start_matches(['v', 'V'])
                .split('.')
                .map(|part| part.parse::<u32>().unwrap_or(0))
                .collect();
            Some((key, bin))
        })
        .collect();
    versions.sort_by(|a, b| b.0.cmp(&a.0));
    versions.into_iter().next().map(|(_, bin)| bin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_priority_and_deduplication() -> std::io::Result<()> {
        let home = std::env::temp_dir();
        let local = home.join(".local/bin");
        let pinned = home.join("pinned");
        let base =
            std::env::join_paths([&pinned, &local, &pinned]).map_err(std::io::Error::other)?;
        for (prefer, first) in [(true, &local), (false, &pinned)] {
            let path = augment_path(Some(&base), Some(&home), prefer)
                .ok_or_else(|| std::io::Error::other("缺少 PATH"))?;
            let dirs: Vec<_> = std::env::split_paths(&path).collect();
            assert_eq!(dirs.first(), Some(first));
            assert_eq!(dirs.iter().filter(|dir| *dir == &pinned).count(), 1);
            assert_eq!(dirs.iter().filter(|dir| *dir == &local).count(), 1);
            assert!(dirs.iter().all(|p| !p.as_os_str().is_empty()));
        }
        Ok(())
    }

    #[test]
    fn collect_extra_bin_dirs_picks_newest_nvm_version() {
        let dir = std::env::temp_dir().join(format!("mesh-path-test-{}", std::process::id()));
        assert!(std::fs::create_dir(&dir).is_ok());
        let old_bin = dir.join(".nvm/versions/node/v18.20.0/bin");
        let new_bin = dir.join(".nvm/versions/node/v22.14.0/bin");
        let cargo_bin = dir.join(".cargo/bin");
        assert!(std::fs::create_dir_all(&old_bin).is_ok());
        assert!(std::fs::create_dir_all(&new_bin).is_ok());
        assert!(std::fs::create_dir_all(&cargo_bin).is_ok());

        let found = collect_extra_bin_dirs(&dir);
        assert!(found.contains(&cargo_bin));
        assert!(found.contains(&new_bin));
        assert!(!found.contains(&old_bin));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_home_falls_back_to_userprofile_when_home_empty_or_missing() {
        assert_eq!(
            resolve_home_env(None, Some(OsString::from("C:\\Users\\demo"))),
            Some(OsString::from("C:\\Users\\demo"))
        );
        assert_eq!(
            resolve_home_env(
                Some(OsString::new()),
                Some(OsString::from("C:\\Users\\demo"))
            ),
            Some(OsString::from("C:\\Users\\demo"))
        );
        assert_eq!(
            resolve_home_env(
                Some(OsString::from("/Users/demo")),
                Some(OsString::from("C:\\Users\\demo"))
            ),
            Some(OsString::from("/Users/demo"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn empty_or_colon_only_path_falls_back_to_unix_system_dirs() {
        for raw in ["", ":::"] {
            let path =
                augment_path(Some(OsStr::new(raw)), None, false).expect("空 PATH 应兜底系统目录");
            let dirs: Vec<_> = std::env::split_paths(&path).collect();
            assert!(dirs.contains(&PathBuf::from("/usr/bin")));
            assert!(dirs.contains(&PathBuf::from("/bin")));
        }
    }
}
