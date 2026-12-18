//! 仅为当前子进程补齐桌面 Hub 常缺少的工具目录。不读取登录脚本，不修改父进程的环境。
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const SEARCH_PATH_CACHE_TTL: Duration = Duration::from_secs(60);

struct CachedPath {
    key: (
        bool,
        Option<OsString>,
        Option<OsString>,
        Option<OsString>,
        Option<OsString>,
    ),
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
    let mise_data_dir = std::env::var_os("MISE_DATA_DIR");
    let asdf_data_dir = std::env::var_os("ASDF_DATA_DIR");
    let key = (
        prefer_local,
        base.clone(),
        home.clone(),
        mise_data_dir.clone(),
        asdf_data_dir.clone(),
    );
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
    let value = augment_path_with_env(
        base.as_deref(),
        home_path.as_deref(),
        mise_data_dir.as_deref(),
        asdf_data_dir.as_deref(),
        prefer_local,
    )
    .or(base);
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

#[cfg(test)]
fn augment_path(base: Option<&OsStr>, home: Option<&Path>, prefer_local: bool) -> Option<OsString> {
    augment_path_with_env(base, home, None, None, prefer_local)
}

fn augment_path_with_env(
    base: Option<&OsStr>,
    home: Option<&Path>,
    mise_data_dir: Option<&OsStr>,
    asdf_data_dir: Option<&OsStr>,
    prefer_local: bool,
) -> Option<OsString> {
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
    for dir in collect_extra_bin_dirs_with_env(home, mise_data_dir, asdf_data_dir) {
        add(dir);
    }
    if parts.is_empty() {
        None
    } else {
        std::env::join_paths(parts).ok()
    }
}

/// 解析工具版本管理器的 shims 目录（优先尊重绝对路径环境变量，否则回退到 HOME 下默认目录）。
fn resolve_shims_dir(
    data_dir_env: Option<&OsStr>,
    home: Option<&Path>,
    default_data_rel: &str,
) -> Option<PathBuf> {
    let data_dir = data_dir_env
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.map(|h| h.join(default_data_rel)))?;
    Some(data_dir.join("shims"))
}

/// 收集桌面端图形启动时常缺失的 CLI 安装目录（cargo、bun、npm、volta、fnm、nvm、mise、asdf 等）。
#[cfg(test)]
fn collect_extra_bin_dirs(home: &Path) -> Vec<PathBuf> {
    collect_extra_bin_dirs_with_env(Some(home), None, None)
}

fn collect_extra_bin_dirs_with_env(
    home: Option<&Path>,
    mise_data_dir: Option<&OsStr>,
    asdf_data_dir: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_if_dir = |candidate: PathBuf| {
        if candidate.is_dir() && !dirs.contains(&candidate) {
            dirs.push(candidate);
        }
    };
    if let Some(home) = home {
        for rel in [
            ".cargo/bin",
            ".bun/bin",
            ".npm-global/bin",
            ".volta/bin",
            ".fnm/current/bin",
            ".nvm/current/bin",
        ] {
            push_if_dir(home.join(rel));
        }
    }
    // 版本管理器 shims（尊重 MISE_DATA_DIR / ASDF_DATA_DIR，并优先于 nvm 旧目录兜底）。
    for (env_val, default_rel) in [
        (mise_data_dir, ".local/share/mise"),
        (asdf_data_dir, ".asdf"),
    ] {
        if let Some(shims) = resolve_shims_dir(env_val, home, default_rel) {
            push_if_dir(shims);
        }
    }
    if let Some(home) = home
        && let Some(nvm_bin) = latest_nvm_node_bin(home)
    {
        push_if_dir(nvm_bin);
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

    #[test]
    fn collect_extra_bin_dirs_includes_default_mise_and_asdf_shims_before_nvm_fallback() {
        let dir =
            std::env::temp_dir().join(format!("mesh-path-shims-default-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mise_shims = dir.join(".local/share/mise/shims");
        let asdf_shims = dir.join(".asdf/shims");
        let nvm_bin = dir.join(".nvm/versions/node/v22.14.0/bin");
        assert!(std::fs::create_dir_all(&mise_shims).is_ok());
        assert!(std::fs::create_dir_all(&asdf_shims).is_ok());
        assert!(std::fs::create_dir_all(&nvm_bin).is_ok());

        let found = collect_extra_bin_dirs(&dir);
        let mise_pos = found.iter().position(|p| p == &mise_shims);
        let asdf_pos = found.iter().position(|p| p == &asdf_shims);
        let nvm_pos = found.iter().position(|p| p == &nvm_bin);
        assert!(mise_pos.is_some());
        assert!(asdf_pos.is_some());
        assert!(nvm_pos.is_some());
        assert!(mise_pos < asdf_pos && asdf_pos < nvm_pos);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mise_and_asdf_data_dir_env_override_defaults_and_deduplicate() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("mesh-path-shims-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let default_mise = home.join(".local/share/mise/shims");
        let default_asdf = home.join(".asdf/shims");
        let custom_mise = root.join("custom-mise");
        let custom_mise_shims = custom_mise.join("shims");
        let custom_asdf = root.join("custom-asdf");
        let custom_asdf_shims = custom_asdf.join("shims");
        for p in [
            &default_mise,
            &default_asdf,
            &custom_mise_shims,
            &custom_asdf_shims,
        ] {
            std::fs::create_dir_all(p)?;
        }

        // 自定义绝对路径覆盖默认目录，且相对路径/空值回退默认目录。
        let found = collect_extra_bin_dirs_with_env(
            Some(&home),
            Some(custom_mise.as_os_str()),
            Some(custom_asdf.as_os_str()),
        );
        assert!(found.contains(&custom_mise_shims));
        assert!(found.contains(&custom_asdf_shims));
        assert!(!found.contains(&default_mise));
        assert!(!found.contains(&default_asdf));

        let fallback = collect_extra_bin_dirs_with_env(
            Some(&home),
            Some(OsStr::new("relative/mise")),
            Some(OsStr::new("")),
        );
        assert!(fallback.contains(&default_mise));
        assert!(fallback.contains(&default_asdf));

        // 已在 PATH 中存在的 shims 保持原优先级且不重复追加。
        let pinned = root.join("pinned");
        let base = std::env::join_paths([&custom_mise_shims, &pinned, &custom_mise_shims])
            .map_err(std::io::Error::other)?;
        let merged = augment_path_with_env(
            Some(&base),
            Some(&home),
            Some(custom_mise.as_os_str()),
            Some(custom_asdf.as_os_str()),
            false,
        )
        .ok_or_else(|| std::io::Error::other("缺少合并后 PATH"))?;
        let dirs: Vec<_> = std::env::split_paths(&merged).collect();
        assert_eq!(dirs.first(), Some(&custom_mise_shims));
        assert_eq!(dirs.iter().filter(|d| *d == &custom_mise_shims).count(), 1);
        assert_eq!(dirs.iter().filter(|d| *d == &custom_asdf_shims).count(), 1);

        // 无 HOME 时仍可通过绝对路径 MISE_DATA_DIR/ASDF_DATA_DIR 补齐。
        let no_home = collect_extra_bin_dirs_with_env(
            None,
            Some(custom_mise.as_os_str()),
            Some(custom_asdf.as_os_str()),
        );
        assert_eq!(no_home, vec![custom_mise_shims, custom_asdf_shims]);

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }
}
