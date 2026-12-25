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

/// 优雅停止本进程直接拉起的子进程：Unix 先发 `SIGTERM` 并限时轮询等待退出，超时再升级 `SIGKILL` 并回收。
pub(super) fn terminate_child_gracefully(child: &mut Child, timeout: Duration) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let pid = child.id();
    #[cfg(unix)]
    {
        if send_unix_signal(pid, "-TERM") && wait_child_exit(child, timeout) {
            return;
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    #[cfg(windows)]
    {
        if send_windows_taskkill(pid, false) && wait_child_exit(child, timeout) {
            return;
        }
        let _ = send_windows_taskkill(pid, true);
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// 优雅停止经可执行文件路径核验后的复用态 PID（`expected_canon` 须在磁盘替换前预规范化）。
pub(super) fn terminate_pid_gracefully(pid: u32, expected_canon: &Path, timeout: Duration) {
    if pid <= 1 || pid == std::process::id() {
        return;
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
            matches: || process_matches_canonical(pid, expected_canon),
            send_graceful: || send_signal(false),
            wait_exit: || wait_pid_exit(pid, timeout),
            is_alive: || is_pid_alive(pid),
            send_force: || {
                let _ = send_signal(true);
                let _ = wait_pid_exit(pid, KILL_EXIT_WAIT);
            },
        },
        cfg!(windows),
    );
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
) where
    M: FnMut() -> bool,
    G: FnMut() -> bool,
    W: FnMut() -> bool,
    A: FnMut() -> bool,
    F: FnMut(),
{
    // 首次发优雅停机信号前必须重验可执行文件路径，防止等待安装期间 PID 已被复用到无关进程。
    if !(ops.matches)() {
        return;
    }
    let graceful_sent = (ops.send_graceful)();
    if graceful_sent {
        if (ops.wait_exit)() {
            return;
        }
    } else if !escalate_on_graceful_fail {
        return;
    }
    if !(ops.is_alive)() {
        return;
    }
    // 超时升级强杀前再次核验可执行文件路径，防止等待期间 PID 已被系统复用到无关进程。
    if (ops.matches)() {
        (ops.send_force)();
    }
}

/// 核验指定存活 PID 是否确为本机 `mesh-server`（支持显式二进制路径比对或按文件名校验）。
pub(super) fn process_matches_server(
    pid: u32,
    expected_bin: Option<&Path>,
    expected_name: &str,
) -> bool {
    if pid <= 1 {
        return false;
    }
    let expected_canon = expected_bin.and_then(|bin| std::fs::canonicalize(bin).ok());
    let observed_paths = process_executable_candidates(pid);
    if let Some(ref canon) = expected_canon {
        return observed_paths
            .iter()
            .any(|path| paths_match_canonical(path, canon));
    }
    observed_paths
        .iter()
        .any(|path| observed_matches_file_name(path, expected_name))
}

fn process_executable_candidates(pid: u32) -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(target_os = "macos")]
    {
        if let Some(path) = macos_lsof_executable(pid) {
            out.push(path);
        }
        if let Some(path) = macos_ps_comm(pid) {
            out.push(path);
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(path) = std::fs::read_link(format!("/proc/{pid}/exe")) {
            out.push(path);
        }
    }
    #[cfg(windows)]
    {
        if let Some(path) = windows_process_executable(pid) {
            out.push(path);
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
    if pid <= 1 || pid == std::process::id() {
        return false;
    }
    process_executable_candidates(pid)
        .iter()
        .any(|path| paths_match_canonical(path, expected_canon))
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
fn macos_lsof_executable(pid: u32) -> Option<PathBuf> {
    let pid_arg = pid.to_string();
    let stdout = command_stdout(
        "/usr/sbin/lsof",
        &["-a", "-p", &pid_arg, "-d", "txt", "-Fn"],
    )?;
    parse_lsof_txt_path(&stdout)
}

#[cfg(target_os = "macos")]
fn macos_ps_comm(pid: u32) -> Option<PathBuf> {
    let pid_arg = pid.to_string();
    let text = command_stdout("/bin/ps", &["-p", &pid_arg, "-o", "comm="])?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

#[cfg(any(target_os = "macos", test))]
fn parse_lsof_txt_path(raw: &str) -> Option<PathBuf> {
    let mut saw_txt = false;
    for line in raw.lines() {
        if line == "ftxt" {
            saw_txt = true;
            continue;
        }
        if saw_txt {
            if let Some(path) = line.strip_prefix('n') {
                let trimmed = path.trim();
                if !trimmed.is_empty() {
                    return Some(PathBuf::from(trimmed));
                }
            }
            saw_txt = false;
        }
    }
    None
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
    let normalize = |p: &Path| crate::commands::strip_windows_verbatim_str(&p.to_string_lossy());
    normalize(left).eq_ignore_ascii_case(&normalize(right))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{
        PidTerminateOps, equal_paths, parse_lsof_txt_path, parse_tasklist_pid_alive,
        paths_match_executable_inner, terminate_pid_with,
    };

    #[test]
    fn terminate_pid_skips_initial_and_force_signals_when_executable_mismatch() {
        let run = |first: bool, second: bool, escalate: bool| -> (usize, usize) {
            let (mut checks, mut graceful, mut force) = (0, 0, 0);
            terminate_pid_with(
                PidTerminateOps {
                    matches: || {
                        checks += 1;
                        if checks == 1 { first } else { second }
                    },
                    send_graceful: || {
                        graceful += 1;
                        true
                    },
                    wait_exit: || false,
                    is_alive: || true,
                    send_force: || force += 1,
                },
                escalate,
            );
            (graceful, force)
        };
        // 首次核验即不匹配（PID 已复用）：不发初始信号也不升级强杀。
        assert_eq!(run(false, false, true), (0, 0));
        // 首次匹配发优雅信号，超时后重验不匹配：不升级强杀。
        assert_eq!(run(true, false, false), (1, 0));
        // 两次核验均匹配且超时仍存活：升级强杀。
        assert_eq!(run(true, true, false), (1, 1));
    }

    #[test]
    fn parses_tasklist_csv_pid_liveness_across_locales() {
        assert!(parse_tasklist_pid_alive(
            "\"mesh-server.exe\",\"4242\",\"Console\",\"1\",\"12,340 K\"\r\n",
            4242
        ));
        assert!(!parse_tasklist_pid_alive(
            "\"mesh-server.exe\",\"42420\",\"Console\",\"1\",\"12,340 K\"\r\n",
            4242
        ));
        assert!(!parse_tasklist_pid_alive(
            "INFO: No tasks are running which match the specified criteria.\r\n",
            4242
        ));
        assert!(!parse_tasklist_pid_alive(
            "信息: 没有运行的任务匹配指定标准。\r\n",
            4242
        ));
    }

    #[test]
    fn parses_first_lsof_txt_entry_including_spaces() {
        let sample = "p1234\nftxt\nn/Applications/Mesh Agent.app/Contents/MacOS/mesh-server\nftxt\nn/usr/lib/dyld\n";
        assert_eq!(
            parse_lsof_txt_path(sample),
            Some(PathBuf::from(
                "/Applications/Mesh Agent.app/Contents/MacOS/mesh-server"
            ))
        );
        assert_eq!(parse_lsof_txt_path("p1234\nfcwd\nn/tmp\n"), None);
    }

    #[test]
    fn matches_expected_executable_strictly_and_handles_deleted_suffix() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let embedded = dir.path().join("mesh-server");
        let external = dir.path().join("external-mesh-server");
        std::fs::write(&embedded, b"bin").map_err(|e| e.to_string())?;
        std::fs::write(&external, b"bin").map_err(|e| e.to_string())?;

        assert!(paths_match_executable_inner(
            &embedded, &embedded, false, false
        ));
        assert!(!paths_match_executable_inner(
            &external, &embedded, false, false
        ));
        assert!(!paths_match_executable_inner(
            Path::new("mesh-server"),
            &embedded,
            false,
            false
        ));

        let deleted = PathBuf::from(format!("{} (deleted)", embedded.display()));
        assert!(paths_match_executable_inner(
            &deleted, &embedded, true, false
        ));
        assert!(!paths_match_executable_inner(
            &deleted, &embedded, false, false
        ));

        let upper_name = dir.path().join("MESH-SERVER");
        assert!(paths_match_executable_inner(
            &upper_name,
            &embedded,
            false,
            true
        ));
        assert!(equal_paths(
            Path::new(r"\\?\C:\Program Files\MeshAgent\MESH-SERVER.EXE"),
            Path::new(r"C:\program files\meshagent\mesh-server.exe"),
            true
        ));
        assert!(equal_paths(
            Path::new(r"\\?\UNC\fileserver\share\MeshAgent\MESH-SERVER.EXE"),
            Path::new(r"\\fileserver\share\meshagent\mesh-server.exe"),
            true
        ));
        assert!(!equal_paths(
            Path::new("/tmp/MESH-SERVER"),
            Path::new("/tmp/mesh-server"),
            false
        ));
        Ok(())
    }
}
