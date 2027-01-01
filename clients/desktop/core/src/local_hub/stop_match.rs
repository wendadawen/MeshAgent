//! 同机 Hub 进程可执行文件路径核验、vnode 身份采集与热更新备份包（`.meshagent-backup-<pid>.app`）匹配。

use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[cfg(any(target_os = "macos", windows))]
use super::command_stdout;

/// `server.json` 元数据指纹（`mtime` + `len` + Unix `(dev, ino)`），用于安全缓存只读状态查询中的 PID 身份核验。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ServerFileStamp {
    pub(in crate::local_hub) mtime_secs: u64,
    pub(in crate::local_hub) mtime_nanos: u32,
    pub(in crate::local_hub) len: u64,
    #[cfg(unix)]
    pub(in crate::local_hub) dev: u64,
    #[cfg(unix)]
    pub(in crate::local_hub) ino: u64,
}

impl ServerFileStamp {
    pub(in crate::local_hub) fn from_metadata(meta: &std::fs::Metadata) -> Self {
        let (mtime_secs, mtime_nanos) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or((0, 0), |d| (d.as_secs(), d.subsec_nanos()));
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        Self {
            mtime_secs,
            mtime_nanos,
            len: meta.len(),
            #[cfg(unix)]
            dev,
            #[cfg(unix)]
            ino,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VerifiedPidEntry {
    pid: u32,
    stamp: ServerFileStamp,
    expected_bin: Option<PathBuf>,
    managed_pid: Option<u32>,
}

const MAX_PID_CACHE_ENTRIES: usize = 32;

fn verified_pid_cache() -> &'static Mutex<Vec<VerifiedPidEntry>> {
    static CACHE: OnceLock<Mutex<Vec<VerifiedPidEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

pub(in crate::local_hub) fn is_pid_verified_cached(
    pid: u32,
    stamp: ServerFileStamp,
    expected_bin: Option<&Path>,
    managed_pid: Option<u32>,
) -> bool {
    let Ok(guard) = verified_pid_cache().lock() else {
        return false;
    };
    guard.iter().any(|entry| {
        entry.pid == pid
            && entry.stamp == stamp
            && entry.expected_bin.as_deref() == expected_bin
            && entry.managed_pid == managed_pid
    })
}

pub(in crate::local_hub) fn record_pid_verified(
    pid: u32,
    stamp: ServerFileStamp,
    expected_bin: Option<&Path>,
    managed_pid: Option<u32>,
) {
    let Ok(mut guard) = verified_pid_cache().lock() else {
        return;
    };
    guard.retain(|e| {
        !(e.pid == pid
            && e.stamp == stamp
            && e.expected_bin.as_deref() == expected_bin
            && e.managed_pid == managed_pid)
    });
    if guard.len() >= MAX_PID_CACHE_ENTRIES {
        guard.remove(0);
    }
    guard.push(VerifiedPidEntry {
        pid,
        stamp,
        expected_bin: expected_bin.map(Path::to_path_buf),
        managed_pid,
    });
}

pub(in crate::local_hub) fn invalidate_pid_cache(pid: u32) {
    if let Ok(mut guard) = verified_pid_cache().lock() {
        guard.retain(|e| e.pid != pid);
    }
}

pub(in crate::local_hub) fn invalidate_pid_cache_for_stamp(pid: u32, stamp: ServerFileStamp) {
    if let Ok(mut guard) = verified_pid_cache().lock() {
        guard.retain(|e| !(e.pid == pid && e.stamp == stamp));
    }
}

/// Unix 文件身份（`dev`, `ino`），用于在 macOS `.app` 整体目录交换后仍精确核验原运行二进制。
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::local_hub) struct FileId {
    pub(super) dev: u64,
    pub(super) ino: u64,
}

#[derive(Debug, Clone)]
pub(super) struct ObservedExecutable {
    pub(super) path: PathBuf,
    #[cfg(unix)]
    pub(super) file_id: Option<FileId>,
}

/// 核验指定存活 PID 是否确为本机 `mesh-server`（显式指定路径但无法规范化时严格拒绝，禁止回退文件名匹配）。
pub(in crate::local_hub) fn process_matches_server(
    pid: u32,
    expected_bin: Option<&Path>,
    expected_name: &str,
) -> bool {
    if pid <= 1 {
        return false;
    }
    if let Some(bin) = expected_bin {
        let Ok(canon) = std::fs::canonicalize(bin) else {
            return false;
        };
        return process_executable_candidates(pid)
            .iter()
            .any(|cand| paths_match_canonical(&cand.path, &canon));
    }
    process_executable_candidates(pid)
        .iter()
        .any(|cand| observed_matches_file_name(&cand.path, expected_name))
}

/// 匹配内嵌 Hub 进程可执行文件（同时兼容同级热更新保留的 `.meshagent-backup-<pid>.app/...` 路径），
/// 并返回进程实际命中的映像路径与 Unix `(dev, ino)` 供后续停机二次重验。
pub(super) fn match_embedded_executable(
    pid: u32,
    expected_canon: &Path,
) -> Option<ObservedExecutable> {
    if pid <= 1 || pid == std::process::id() {
        return None;
    }
    process_executable_candidates(pid)
        .into_iter()
        .find(|cand| paths_match_canonical(&cand.path, expected_canon))
}

/// 读取指定进程的第一个受信任映像身份（供托管 PID 在更新前预采集 `(dev, ino)`）。
pub(super) fn observe_pid_executable(pid: u32) -> Option<ObservedExecutable> {
    if pid <= 1 || pid == std::process::id() {
        return None;
    }
    process_executable_candidates(pid).into_iter().next()
}

/// 核对进程归属：Unix 下若提供预采样的 `(dev, ino)` 则按内核 vnode 精确匹配，
/// 确保 macOS `.app` 整体目录交换后仍可识别并停掉旧版内嵌 Hub，同时防同路径替换误杀。
pub(super) fn process_matches_target(
    pid: u32,
    expected_canon: &Path,
    #[cfg(unix)] expected_file_id: Option<FileId>,
) -> bool {
    if pid <= 1 || pid == std::process::id() {
        return false;
    }
    let candidates = process_executable_candidates(pid);
    #[cfg(unix)]
    if let Some(exp_id) = expected_file_id {
        return candidates.iter().any(|cand| cand.file_id == Some(exp_id));
    }
    candidates
        .iter()
        .any(|cand| paths_match_canonical(&cand.path, expected_canon))
}

#[cfg(all(test, target_os = "macos"))]
pub(super) fn file_id_of_path(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some(FileId {
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

pub(super) fn process_executable_candidates(pid: u32) -> Vec<ObservedExecutable> {
    let mut out = Vec::new();
    #[cfg(target_os = "macos")]
    {
        // 仅信任内核映像路径与 vnode 身份 lsof ftxt，禁止回退可伪造 argv[0] 的 `ps -o comm=`。
        if let Some(entry) = macos_lsof_executable(pid) {
            out.push(entry);
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::os::unix::fs::MetadataExt;
        let exe_link = format!("/proc/{pid}/exe");
        if let Ok(path) = std::fs::read_link(&exe_link) {
            let file_id = std::fs::metadata(&exe_link).ok().map(|meta| FileId {
                dev: meta.dev(),
                ino: meta.ino(),
            });
            out.push(ObservedExecutable { path, file_id });
        }
    }
    #[cfg(windows)]
    {
        if let Some(path) = windows_process_executable(pid) {
            out.push(ObservedExecutable { path });
        }
    }
    out
}

fn strip_deleted_suffix(observed: &Path, strip_deleted: bool) -> PathBuf {
    if strip_deleted {
        observed
            .to_str()
            .and_then(|s| s.strip_suffix(" (deleted)"))
            .map(PathBuf::from)
            .unwrap_or_else(|| observed.to_path_buf())
    } else {
        observed.to_path_buf()
    }
}

fn observed_matches_file_name(observed: &Path, expected_name: &str) -> bool {
    let cleaned = strip_deleted_suffix(observed, cfg!(all(unix, not(target_os = "macos"))));
    let Some(name) = cleaned.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if cfg!(windows) {
        name.eq_ignore_ascii_case(expected_name)
    } else {
        name == expected_name
    }
}

#[cfg(target_os = "macos")]
fn macos_lsof_executable(pid: u32) -> Option<ObservedExecutable> {
    let pid_arg = pid.to_string();
    let stdout = command_stdout(
        "/usr/sbin/lsof",
        &["-a", "-p", &pid_arg, "-d", "txt", "-F", "Dni"],
    )?;
    parse_lsof_txt_entry(&stdout)
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn parse_lsof_txt_entry(raw: &str) -> Option<ObservedExecutable> {
    let mut in_txt = false;
    #[cfg(unix)]
    let (mut dev, mut ino): (Option<u64>, Option<u64>) = (None, None);
    let mut path: Option<PathBuf> = None;
    let finish = |p: Option<PathBuf>, #[cfg(unix)] d: Option<u64>, #[cfg(unix)] i: Option<u64>| {
        p.map(|path| ObservedExecutable {
            path,
            #[cfg(unix)]
            file_id: d.zip(i).map(|(dev, ino)| FileId { dev, ino }),
        })
    };
    for line in raw.lines() {
        if let Some(fd) = line.strip_prefix('f') {
            if in_txt
                && let Some(entry) = finish(
                    path.take(),
                    #[cfg(unix)]
                    dev.take(),
                    #[cfg(unix)]
                    ino.take(),
                )
            {
                return Some(entry);
            }
            in_txt = fd == "txt";
            #[cfg(unix)]
            {
                dev = None;
                ino = None;
            }
            path = None;
            continue;
        }
        if !in_txt {
            continue;
        }
        #[cfg(unix)]
        if let Some(raw_dev) = line.strip_prefix('D') {
            let trimmed = raw_dev.trim();
            dev = if let Some(hex) = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
            {
                u64::from_str_radix(hex, 16).ok()
            } else {
                trimmed.parse::<u64>().ok()
            };
            continue;
        }
        #[cfg(unix)]
        if let Some(raw_ino) = line.strip_prefix('i') {
            ino = raw_ino.trim().parse::<u64>().ok();
            continue;
        }
        if let Some(raw_path) = line.strip_prefix('n') {
            let trimmed = raw_path.trim();
            if !trimmed.is_empty() {
                path = Some(PathBuf::from(trimmed));
            }
        }
    }
    if in_txt {
        finish(
            path,
            #[cfg(unix)]
            dev,
            #[cfg(unix)]
            ino,
        )
    } else {
        None
    }
}

#[cfg(windows)]
fn windows_process_executable(pid: u32) -> Option<PathBuf> {
    let script = format!("(Get-Process -Id {pid} -ErrorAction SilentlyContinue).Path");
    let text = command_stdout(
        "powershell.exe",
        &["-NoProfile", "-NonInteractive", "-Command", &script],
    )?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

fn paths_match_canonical(observed: &Path, expected_canon: &Path) -> bool {
    paths_match_canonical_inner(
        observed,
        expected_canon,
        cfg!(all(unix, not(target_os = "macos"))),
        cfg!(windows),
    )
}

pub(super) fn paths_match_canonical_inner(
    observed: &Path,
    expected_canon: &Path,
    strip_deleted: bool,
    ignore_case: bool,
) -> bool {
    let cleaned = strip_deleted_suffix(observed, strip_deleted);
    if !cleaned.is_absolute() {
        return false;
    }
    if let Some(observed_canon) = canonicalize_or_parent(&cleaned)
        && equal_paths(&observed_canon, expected_canon, ignore_case)
    {
        return true;
    }
    match_backup_bundle_path(&cleaned, expected_canon, ignore_case)
}

/// 识别同级热更新备份目录 `.meshagent-backup-<pid>.app/<rel>`，确保保留的旧版 Hub
/// 在下次强制/跨协议更新或空闲切新时仍能被精确识别并停止。
fn match_backup_bundle_path(observed: &Path, expected_canon: &Path, ignore_case: bool) -> bool {
    if observed
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
    {
        return false;
    }
    let Some((exp_parent, exp_rel)) = split_outer_app_bundle(expected_canon) else {
        return false;
    };
    let rel_len = exp_rel.components().count();
    let obs_parts: Vec<Component<'_>> = observed.components().collect();
    let Some(rel_start) = obs_parts.len().checked_sub(rel_len) else {
        return false;
    };
    let Some(bundle_idx) = rel_start.checked_sub(1) else {
        return false;
    };
    let Component::Normal(bundle_os) = obs_parts[bundle_idx] else {
        return false;
    };
    let Some(bundle_name) = bundle_os.to_str() else {
        return false;
    };
    if !is_backup_bundle_dir_name(bundle_name) {
        return false;
    }
    let obs_parent: PathBuf = obs_parts[..bundle_idx].iter().collect();
    let obs_rel: PathBuf = obs_parts[rel_start..].iter().collect();
    let (Ok(obs_parent_canon), Ok(exp_parent_canon)) = (
        std::fs::canonicalize(&obs_parent),
        std::fs::canonicalize(&exp_parent),
    ) else {
        return false;
    };
    equal_paths(&obs_parent_canon, &exp_parent_canon, ignore_case)
        && equal_paths(&obs_rel, &exp_rel, ignore_case)
}

fn is_backup_bundle_dir_name(name: &str) -> bool {
    let Some(suffix) = name
        .strip_prefix(".meshagent-backup-")
        .and_then(|rest| rest.strip_suffix(".app"))
    else {
        return false;
    };
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match suffix.split_once('-') {
        None => is_digits(suffix),
        Some((pid, nonce)) => is_digits(pid) && is_digits(nonce),
    }
}

fn split_outer_app_bundle(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let parts: Vec<Component<'_>> = path.components().collect();
    let bundle_idx = parts.iter().position(|comp| {
        matches!(comp, Component::Normal(name) if Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app")))
    })?;
    if bundle_idx + 1 >= parts.len() {
        return None;
    }
    let parent: PathBuf = parts[..bundle_idx].iter().collect();
    let rel: PathBuf = parts[bundle_idx + 1..].iter().collect();
    if parent.as_os_str().is_empty() || rel.as_os_str().is_empty() {
        return None;
    }
    Some((parent, rel))
}

fn canonicalize_or_parent(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok().or_else(|| {
        Some(
            std::fs::canonicalize(path.parent()?)
                .ok()?
                .join(path.file_name()?),
        )
    })
}

pub(super) fn equal_paths(left: &Path, right: &Path, ignore_case: bool) -> bool {
    if !ignore_case {
        return left == right;
    }
    let norm = |p: &Path| {
        crate::commands::strip_windows_verbatim_str(&p.to_string_lossy()).replace('/', "\\")
    };
    norm(left).eq_ignore_ascii_case(&norm(right))
}
