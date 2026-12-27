//! 同机 Hub 进程可执行文件路径核验与优雅停机（Unix 先发 `SIGTERM` 等待退出，超时再升级 `SIGKILL`）。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const TERMINATE_POLL_STEP: Duration = Duration::from_millis(120);
#[cfg(not(windows))]
const TERMINATE_POLL_STEP: Duration = Duration::from_millis(100);
const KILL_EXIT_WAIT: Duration = Duration::from_secs(1);
#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Unix 文件身份（`dev`, `ino`），用于在 macOS `.app` 整体目录交换后仍精确核验原运行二进制。
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileId {
    pub(super) dev: u64,
    pub(super) ino: u64,
}

#[derive(Debug, Clone)]
struct ObservedExecutable {
    path: PathBuf,
    #[cfg(unix)]
    file_id: Option<FileId>,
}

/// 优雅停机执行结果，用于严格区分「本次实际停掉进程」与「早已退出 / 核验失配未发信号」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TerminateOutcome {
    AlreadyExited,
    Stopped,
    SkippedMismatch,
    StillAlive,
}

/// 优雅停止本进程直接拉起的子进程：Unix 先发 `SIGTERM` 并限时轮询等待退出，超时再升级 `SIGKILL` 并回收。
pub(super) fn terminate_child_gracefully(child: &mut Child, timeout: Duration) -> TerminateOutcome {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return TerminateOutcome::AlreadyExited;
    }
    let pid = child.id();
    #[cfg(unix)]
    let graceful_sent = send_unix_signal(pid, "-TERM");
    #[cfg(windows)]
    let graceful_sent = send_windows_taskkill(pid, false);

    if graceful_sent && wait_child_exit(child, timeout) {
        return TerminateOutcome::Stopped;
    }
    if matches!(child.try_wait(), Ok(Some(_))) {
        return if graceful_sent {
            TerminateOutcome::Stopped
        } else {
            TerminateOutcome::AlreadyExited
        };
    }
    #[cfg(windows)]
    let _ = send_windows_taskkill(pid, true);
    let _ = child.kill();
    match child.wait() {
        Ok(_) => TerminateOutcome::Stopped,
        Err(_) => TerminateOutcome::StillAlive,
    }
}

/// 优雅停止经可执行文件路径核验后的复用态 PID（`expected_canon` 须在磁盘替换前预规范化）。
pub(super) fn terminate_pid_gracefully(
    pid: u32,
    expected_canon: &Path,
    #[cfg(unix)] expected_file_id: Option<FileId>,
    timeout: Duration,
) -> TerminateOutcome {
    if pid <= 1 || pid == std::process::id() {
        return TerminateOutcome::SkippedMismatch;
    }
    let send_signal = |force: bool| {
        #[cfg(unix)]
        {
            send_unix_signal(pid, if force { "-KILL" } else { "-TERM" })
        }
        #[cfg(windows)]
        {
            send_windows_taskkill(pid, force)
        }
    };
    terminate_pid_with(
        PidTerminateOps {
            matches: || {
                process_matches_target(
                    pid,
                    expected_canon,
                    #[cfg(unix)]
                    expected_file_id,
                )
            },
            send_graceful: || send_signal(false),
            wait_exit: || wait_pid_exit(pid, timeout),
            is_alive: || is_pid_alive(pid),
            send_force: || {
                let _ = send_signal(true);
                let _ = wait_pid_exit(pid, KILL_EXIT_WAIT);
            },
        },
        cfg!(windows),
    )
}

struct PidTerminateOps<M, G, W, A, F> {
    matches: M,
    send_graceful: G,
    wait_exit: W,
    is_alive: A,
    send_force: F,
}

fn terminate_pid_with<M, G, W, A, F>(
    mut ops: PidTerminateOps<M, G, W, A, F>,
    escalate_on_graceful_fail: bool,
) -> TerminateOutcome
where
    M: FnMut() -> bool,
    G: FnMut() -> bool,
    W: FnMut() -> bool,
    A: FnMut() -> bool,
    F: FnMut(),
{
    if !(ops.is_alive)() {
        return TerminateOutcome::AlreadyExited;
    }
    // 首次发优雅停机信号前必须重验可执行文件路径，防止等待安装期间 PID 已被复用到无关进程或路径变更。
    if !(ops.matches)() {
        return if (ops.is_alive)() {
            TerminateOutcome::SkippedMismatch
        } else {
            TerminateOutcome::AlreadyExited
        };
    }
    let graceful_sent = (ops.send_graceful)();
    if graceful_sent {
        if (ops.wait_exit)() {
            return TerminateOutcome::Stopped;
        }
    } else if !escalate_on_graceful_fail {
        return if (ops.is_alive)() {
            TerminateOutcome::StillAlive
        } else {
            TerminateOutcome::AlreadyExited
        };
    }
    if !(ops.is_alive)() {
        return if graceful_sent {
            TerminateOutcome::Stopped
        } else {
            TerminateOutcome::AlreadyExited
        };
    }
    // 超时升级强杀前再次核验可执行文件路径，防止等待期间 PID 已被系统复用到无关进程。
    if !(ops.matches)() {
        return if (ops.is_alive)() {
            TerminateOutcome::SkippedMismatch
        } else if graceful_sent {
            TerminateOutcome::Stopped
        } else {
            TerminateOutcome::AlreadyExited
        };
    }
    (ops.send_force)();
    if (ops.is_alive)() {
        TerminateOutcome::StillAlive
    } else {
        TerminateOutcome::Stopped
    }
}

/// 核验指定存活 PID 是否确为本机 `mesh-server`（显式指定路径但无法规范化时严格拒绝，禁止回退文件名匹配）。
pub(super) fn process_matches_server(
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

#[cfg(unix)]
pub(super) fn file_id_of_path(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some(FileId {
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

fn process_executable_candidates(pid: u32) -> Vec<ObservedExecutable> {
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

/// 使用已预规范化的期望路径核对进程归属（支持磁盘覆盖/删除旧二进制后继续比对）。
pub(super) fn process_matches_canonical(pid: u32, expected_canon: &Path) -> bool {
    process_matches_target(
        pid,
        expected_canon,
        #[cfg(unix)]
        None,
    )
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

fn wait_until(timeout: Duration, mut check: impl FnMut() -> Option<bool>) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(done) = check() {
            return done;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(TERMINATE_POLL_STEP);
    }
}

fn wait_child_exit(child: &mut Child, timeout: Duration) -> bool {
    wait_until(timeout, || match child.try_wait() {
        Ok(Some(_)) => Some(true),
        Ok(None) => None,
        Err(_) => Some(false),
    })
}

fn wait_pid_exit(pid: u32, timeout: Duration) -> bool {
    wait_until(timeout, || (!is_pid_alive(pid)).then_some(true))
}

#[cfg(any(target_os = "macos", windows))]
fn silent_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.stdin(Stdio::null()).stderr(Stdio::null());
    cmd
}

#[cfg(any(target_os = "macos", windows))]
fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = silent_command(program).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(any(unix, windows))]
fn command_ok(program: &str, args: &[&str]) -> bool {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(target_os = "macos")]
pub(super) fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // 单次 /bin/ps 同时判定进程存在性与僵尸态，避免每轮同时 fork /bin/kill 与 /bin/ps。
    let pid_arg = pid.to_string();
    command_stdout("/bin/ps", &["-p", &pid_arg, "-o", "stat="]).is_some_and(|state| {
        let trimmed = state.trim();
        !trimmed.is_empty() && !trimmed.starts_with('Z')
    })
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // Linux 直接读取 /proc/{pid}/stat，零外部子进程开销。
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    stat.rsplit_once(") ")
        .and_then(|(_, rest)| rest.chars().next())
        .is_some_and(|ch| !matches!(ch, 'Z' | 'X'))
}

#[cfg(unix)]
fn send_unix_signal(pid: u32, signal: &str) -> bool {
    if pid <= 1 || pid > i32::MAX as u32 {
        return false;
    }
    let program = if Path::new("/bin/kill").is_file() {
        "/bin/kill"
    } else {
        "kill"
    };
    command_ok(program, &[signal, &pid.to_string()])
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
fn parse_lsof_txt_entry(raw: &str) -> Option<ObservedExecutable> {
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

#[cfg(test)]
fn parse_lsof_txt_path(raw: &str) -> Option<PathBuf> {
    parse_lsof_txt_entry(raw).map(|entry| entry.path)
}

#[cfg(windows)]
fn send_windows_taskkill(pid: u32, force: bool) -> bool {
    let pid_arg = pid.to_string();
    if force {
        command_ok("taskkill", &["/F", "/T", "/PID", &pid_arg])
    } else {
        command_ok("taskkill", &["/T", "/PID", &pid_arg])
    }
}

#[cfg(any(windows, test))]
fn parse_tasklist_pid_alive(stdout: &str, pid: u32) -> bool {
    let pid_str = pid.to_string();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('"') {
            continue;
        }
        let mut fields = trimmed.split("\",\"");
        let _image = fields.next();
        let Some(raw_pid) = fields.next() else {
            continue;
        };
        if raw_pid.trim_matches('"').trim() == pid_str {
            return true;
        }
    }
    false
}

#[cfg(windows)]
pub(super) fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let filter = format!("PID eq {pid}");
    command_stdout("tasklist", &["/FI", &filter, "/FO", "CSV", "/NH"])
        .is_some_and(|stdout| parse_tasklist_pid_alive(&stdout, pid))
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

#[cfg(test)]
fn paths_match_executable_inner(
    observed: &Path,
    expected: &Path,
    strip_deleted: bool,
    ignore_case: bool,
) -> bool {
    let Ok(expected_canon) = std::fs::canonicalize(expected) else {
        return false;
    };
    paths_match_canonical_inner(observed, &expected_canon, strip_deleted, ignore_case)
}

fn paths_match_canonical_inner(
    observed: &Path,
    expected_canon: &Path,
    strip_deleted: bool,
    ignore_case: bool,
) -> bool {
    let cleaned = strip_deleted_suffix(observed, strip_deleted);
    if !cleaned.is_absolute() {
        return false;
    }
    let Some(observed_canon) = canonicalize_or_parent(&cleaned) else {
        return false;
    };
    equal_paths(&observed_canon, expected_canon, ignore_case)
}

fn canonicalize_or_parent(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return Some(canon);
    }
    let parent = path.parent()?;
    let name = path.file_name()?;
    let canon_parent = std::fs::canonicalize(parent).ok()?;
    Some(canon_parent.join(name))
}

fn equal_paths(left: &Path, right: &Path, ignore_case: bool) -> bool {
    if !ignore_case {
        return left == right;
    }
    let normalize = |p: &Path| {
        crate::commands::strip_windows_verbatim_str(&p.to_string_lossy()).replace('/', "\\")
    };
    normalize(left).eq_ignore_ascii_case(&normalize(right))
}

#[cfg(test)]
#[path = "stop_tests.rs"]
mod tests;
