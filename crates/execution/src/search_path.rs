//! 仅为当前子进程补齐桌面 Hub 常缺少的工具目录，并统一提供跨平台可执行文件查找。不读取登录脚本，不修改父进程环境。
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

#[path = "nvm_version.rs"]
mod nvm_version;

use nvm_version::latest_nvm_node_bin;
#[cfg(test)]
use nvm_version::parse_nvm_version;

const SEARCH_PATH_CACHE_TTL: Duration = Duration::from_secs(60);
const HOME_TOOL_REL_DIRS: &[&str] = &[
    ".cargo/bin",
    ".bun/bin",
    ".npm-global/bin",
    ".volta/bin",
    ".fnm/current/bin",
    ".nvm/current/bin",
];
#[cfg(any(windows, test))]
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";
/// `CreateProcessW` 可直接执行的 Windows 扩展名白名单（拒绝 `.js`/`.vbs` 等脚本宿主关联后缀）。
const DIRECT_WINDOWS_PATHEXT: &[&str] = &[".com", ".exe", ".bat", ".cmd"];

#[derive(Clone, Debug, PartialEq, Eq)]
struct PathCacheKey {
    prefer_local: bool,
    base: Option<OsString>,
    home: Option<OsString>,
    mise_data_dir: Option<OsString>,
    asdf_data_dir: Option<OsString>,
}

/// 缓存探测指纹：感知 TTL 内新创建/删除的工具目录及 `~/.nvm/versions/node` 变更。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ToolDirProbeState {
    dir_exists: Vec<(PathBuf, bool)>,
    nvm_root_state: Option<(bool, Option<SystemTime>)>,
}

struct CachedPath {
    key: PathCacheKey,
    probe: ToolDirProbeState,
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

/// 判断给定路径是否为当前平台可直接执行的普通文件（允许穿透指向可执行文件的符号链接）。
///
/// - Unix：要求普通文件且至少具备一个可执行权限位（`0o111`）；
/// - Windows：要求普通文件且扩展名命中 `CreateProcessW` 直接可执行白名单（`.COM`/`.EXE`/`.BAT`/`.CMD`，大小写不敏感）。
pub fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use nix::unistd::{AccessFlags, faccessat};
        use std::os::unix::fs::PermissionsExt;
        #[cfg(not(target_os = "android"))]
        let flags = nix::fcntl::AtFlags::AT_EACCESS;
        #[cfg(target_os = "android")]
        let flags = nix::fcntl::AtFlags::empty();
        // 同时核验存在至少一个可执行位（防止 root 下 `faccessat(X_OK)` 对 0o644 误判）
        // 与当前进程有效 UID/GID 的真实可执行权限（拦截属主不可执行的 0o601 等场景）。
        meta.permissions().mode() & 0o111 != 0
            && faccessat(None, path, AccessFlags::X_OK, flags).is_ok()
    }
    #[cfg(windows)]
    {
        has_windows_executable_ext(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        true
    }
}

/// 在补齐后的默认搜索路径（`tool_search_path()`）中查找可执行文件。
///
/// 若 `name` 本身包含路径分隔符或盘符前缀，则直接按显式路径解析而不拼接 `PATH` 目录；
/// Windows 下自动应用 `PATHEXT`（跳过无扩展名 POSIX shim），Unix 下严格校验可执行权限位。
pub fn find_binary(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let path = Path::new(name);
    if has_path_components(name, path) {
        return resolve_executable_path(path);
    }
    let search = tool_search_path()?;
    find_binary_in_path(name, &search)
}

/// 在调用方指定的搜索路径（如 `agent_search_path()` 或 `tool_search_path()`）中查找单个可执行文件。
///
/// 若 `name` 本身包含路径分隔符或盘符前缀，则直接按显式路径解析。
pub fn find_binary_in_path(name: &str, search_path: &OsStr) -> Option<PathBuf> {
    #[cfg(windows)]
    let pathext = Some(current_pathext());
    #[cfg(not(windows))]
    let pathext: Option<Vec<String>> = None;
    find_in_path_with_exts(name, search_path, pathext.as_deref(), is_platform_exec_file)
}

/// 路径包含目录分隔符、根或盘符等非纯文件名成分时，视为显式路径而非待拼接的命令名。
fn has_path_components(name: &str, path: &Path) -> bool {
    if name.chars().any(std::path::is_separator) {
        return true;
    }
    let mut comps = path.components();
    !matches!(
        (comps.next(), comps.next()),
        (Some(Component::Normal(_)), None)
    )
}

/// 单个候选路径的文件本体检查（Windows 下扩展名已由 `resolve_candidate_with_exts` 校验，免重复读环境变量）。
fn is_platform_exec_file(path: &Path) -> bool {
    #[cfg(windows)]
    {
        std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
    }
    #[cfg(not(windows))]
    {
        is_executable(path)
    }
}

fn resolve_executable_path(candidate: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    let pathext = Some(current_pathext());
    #[cfg(not(windows))]
    let pathext: Option<Vec<String>> = None;
    resolve_candidate_with_exts(candidate, pathext.as_deref(), is_platform_exec_file)
}

#[cfg(windows)]
fn current_pathext() -> Vec<String> {
    parse_pathext(std::env::var("PATHEXT").ok().as_deref())
}

#[cfg(any(windows, test))]
fn parse_pathext(raw: Option<&str>) -> Vec<String> {
    let source = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_PATHEXT);
    let mut exts = Vec::new();
    for ext in source.split(';').map(str::trim) {
        if DIRECT_WINDOWS_PATHEXT
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(ext))
            && !exts.iter().any(|e: &String| e.eq_ignore_ascii_case(ext))
        {
            exts.push(ext.to_owned());
        }
    }
    if exts.is_empty() {
        DEFAULT_PATHEXT.split(';').map(str::to_owned).collect()
    } else {
        exts
    }
}

fn has_windows_executable_ext(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(OsStr::to_str) else {
        return false;
    };
    DIRECT_WINDOWS_PATHEXT.iter().any(|allowed| {
        allowed
            .strip_prefix('.')
            .is_some_and(|trimmed| trimmed.eq_ignore_ascii_case(ext))
    })
}

fn resolve_candidate_with_exts(
    candidate: &Path,
    pathext: Option<&[String]>,
    check_file: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let Some(exts) = pathext else {
        return check_file(candidate).then(|| candidate.to_path_buf());
    };
    // Windows 下若候选路径已带 CreateProcessW 直接可执行扩展名，仅核验其本身；
    // 文件不存在时直接返回 None，绝不二次拼接双后缀（如 `foo.exe.cmd`）。
    if has_windows_executable_ext(candidate) {
        return check_file(candidate).then(|| candidate.to_path_buf());
    }
    for ext in exts {
        let lower = ext.to_ascii_lowercase();
        let mut with_lower = candidate.as_os_str().to_os_string();
        with_lower.push(&lower);
        let path_lower = PathBuf::from(with_lower);
        if check_file(&path_lower) {
            return Some(path_lower);
        }
        if lower != *ext {
            let mut with_orig = candidate.as_os_str().to_os_string();
            with_orig.push(ext);
            let path_orig = PathBuf::from(with_orig);
            if check_file(&path_orig) {
                return Some(path_orig);
            }
        }
    }
    None
}

/// 仅接受非空、非纯空白、无控制字符（如 `\n`/`\x1b`）且为绝对路径的 `PATH` 目录段（阻断 CWD 劫持与控制符注入）。
fn is_safe_base_dir(dir: &Path) -> bool {
    let bytes = dir.as_os_str().as_encoded_bytes();
    !bytes.is_empty()
        && !bytes.iter().all(|b| b.is_ascii_whitespace())
        && !bytes.iter().any(|&b| b < 0x20 || b == 0x7f)
        && dir.is_absolute()
}

/// 词法归一化绝对路径中的 `.` 与 `..`（不解析符号链接，保留 `/usr/bin` 与 `/bin` 的独立性）。
fn normalize_abs_dir(dir: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in dir.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn find_in_path_with_exts(
    name: &str,
    search_path: &OsStr,
    pathext: Option<&[String]>,
    check_file: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let candidate = Path::new(name);
    if has_path_components(name, candidate) {
        return resolve_candidate_with_exts(candidate, pathext, &check_file);
    }
    std::env::split_paths(search_path)
        .filter(|dir| is_safe_base_dir(dir))
        .find_map(|dir| resolve_candidate_with_exts(&dir.join(name), pathext, &check_file))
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

fn probe_tool_dir_state(key: &PathCacheKey) -> ToolDirProbeState {
    let home = key
        .home
        .as_deref()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let mut candidates = Vec::new();
    #[cfg(unix)]
    for sys in ["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"] {
        candidates.push(PathBuf::from(sys));
    }
    if let Some(home) = &home {
        if !key.prefer_local {
            candidates.push(home.join(".local/bin"));
        }
        for rel in HOME_TOOL_REL_DIRS {
            candidates.push(home.join(rel));
        }
    }
    for (env_val, default_rel) in [
        (key.mise_data_dir.as_deref(), ".local/share/mise"),
        (key.asdf_data_dir.as_deref(), ".asdf"),
    ] {
        if let Some(shims) = resolve_shims_dir(env_val, home.as_deref(), default_rel) {
            candidates.push(shims);
        }
    }
    let dir_exists = candidates
        .into_iter()
        .map(|p| {
            let exists = p.is_dir();
            (p, exists)
        })
        .collect();
    let nvm_root_state = home.map(|h| {
        let nvm_root = h.join(".nvm/versions/node");
        match std::fs::metadata(&nvm_root) {
            Ok(meta) => (meta.is_dir(), meta.modified().ok()),
            Err(_) => (false, None),
        }
    });
    ToolDirProbeState {
        dir_exists,
        nvm_root_state,
    }
}

fn search_path_with_cache(
    cache: &Mutex<Vec<CachedPath>>,
    key: PathCacheKey,
    now: Instant,
) -> Option<OsString> {
    let probe = probe_tool_dir_state(&key);
    if let Ok(guard) = cache.lock()
        && let Some(hit) = guard.iter().find(|e| {
            e.key == key
                && e.probe == probe
                && now.saturating_duration_since(e.at) < SEARCH_PATH_CACHE_TTL
        })
    {
        return hit.value.clone();
    }
    let home_path = key.home.as_deref().map(PathBuf::from);
    let value = augment_path_with_env(
        key.base.as_deref(),
        home_path.as_deref(),
        key.mise_data_dir.as_deref(),
        key.asdf_data_dir.as_deref(),
        key.prefer_local,
    )
    .or_else(|| key.base.clone());
    if let Ok(mut guard) = cache.lock() {
        guard.retain(|e| {
            e.key != key && now.saturating_duration_since(e.at) < SEARCH_PATH_CACHE_TTL
        });
        guard.push(CachedPath {
            key,
            probe,
            value: value.clone(),
            at: now,
        });
    }
    value
}

fn search_path(prefer_local: bool) -> Option<OsString> {
    static CACHE: OnceLock<Mutex<Vec<CachedPath>>> = OnceLock::new();
    let key = PathCacheKey {
        prefer_local,
        base: std::env::var_os("PATH"),
        home: current_home(),
        mise_data_dir: std::env::var_os("MISE_DATA_DIR"),
        asdf_data_dir: std::env::var_os("ASDF_DATA_DIR"),
    };
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    search_path_with_cache(cache, key, Instant::now())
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
        // 预先剔除无法拼入平台 PATH 或含控制字符的目录，并按词法归一化去重（如 `/usr/bin/../bin`）。
        if !is_safe_base_dir(&dir) {
            return;
        }
        let norm = normalize_abs_dir(&dir);
        if !norm.as_os_str().is_empty()
            && std::env::join_paths([norm.as_os_str()]).is_ok()
            && !parts.contains(&norm)
        {
            parts.push(norm);
        }
    };
    if prefer_local && let Some(local) = &local {
        add(local.clone());
    }
    let mut has_existing_base = false;
    if let Some(base) = base {
        for dir in std::env::split_paths(base) {
            if is_safe_base_dir(&dir) {
                if dir.is_dir() {
                    has_existing_base = true;
                }
                add(dir);
            }
        }
    }
    if !has_existing_base {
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
        for rel in HOME_TOOL_REL_DIRS {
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

#[cfg(test)]
#[path = "search_path_tests.rs"]
mod tests;
