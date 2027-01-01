//! 同机 Hub 进程优雅停机与更新停服计划（Unix 先发 `SIGTERM` 等待退出，超时再升级 `SIGKILL`）。

#[path = "stop_match.rs"]
mod matcher;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(unix)]
pub(super) use matcher::FileId;
pub(crate) use matcher::ServerFileStamp;
#[cfg(test)]
use matcher::{equal_paths, parse_lsof_txt_entry, paths_match_canonical_inner};
#[cfg(all(test, target_os = "macos"))]
use matcher::{file_id_of_path, process_executable_candidates, process_matches_target};
pub(super) use matcher::{
    invalidate_pid_cache, invalidate_pid_cache_for_stamp, is_pid_verified_cached,
    process_matches_server, record_pid_verified,
};
use matcher::{match_embedded_executable, observe_pid_executable};

use super::{EmbeddedStopPlan, LocalHub, StopEmbeddedError, VerifiedReused, lock_child, proc};

#[cfg(windows)]
const TERMINATE_POLL_STEP: Duration = Duration::from_millis(120);
#[cfg(not(windows))]
const TERMINATE_POLL_STEP: Duration = Duration::from_millis(100);
const KILL_EXIT_WAIT: Duration = Duration::from_secs(1);
#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 优雅停机执行结果，用于严格区分「本次实际停掉进程」与「早已退出 / 核验失配未发信号」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TerminateOutcome {
    AlreadyExited,
    Stopped,
    SkippedMismatch,
    StillAlive,
}

impl LocalHub {
    /// 在覆盖磁盘安装包之前预解析并核验内嵌 Hub 复用态 PID 与规范路径
    ///（兼容热更新保留的 `.meshagent-backup-<pid>.app/...` 路径及本进程托管 PID）。
    pub async fn prepare_embedded_stop(&self) -> EmbeddedStopPlan {
        let Ok(dir) = self.data_dir() else {
            return EmbeddedStopPlan::default();
        };
        let meta = proc::read_server(&dir).await;
        let target = meta.as_ref().map(proc::tcp_target).unwrap_or_default();
        let pid = meta.map(|meta| meta.pid);
        let managed_pid = self.peek_managed_pid();
        let embedded = self.embedded_server_bin();
        let verified_reused = match pid {
            Some(pid) => tokio::task::spawn_blocking(move || {
                if let Some(bin) = embedded
                    && let Ok(canon) = std::fs::canonicalize(&bin)
                    && let Some(matched) = match_embedded_executable(pid, &canon)
                {
                    return Some(VerifiedReused {
                        pid,
                        expected_canon: matched.path,
                        #[cfg(unix)]
                        file_id: matched.file_id,
                    });
                }
                if managed_pid == Some(pid)
                    && is_pid_alive(pid)
                    && let Some(observed) = observe_pid_executable(pid)
                {
                    return Some(VerifiedReused {
                        pid,
                        expected_canon: observed.path,
                        #[cfg(unix)]
                        file_id: observed.file_id,
                    });
                }
                None
            })
            .await
            .ok()
            .flatten(),
            None => None,
        };
        EmbeddedStopPlan {
            target,
            verified_reused,
        }
    }

    /// 应用内自动更新安装/重启前优雅停止本应用包内嵌的同机 Hub（实时预解析后停服）。
    pub async fn stop_embedded_for_update(&self) -> Result<bool, StopEmbeddedError> {
        let plan = self.prepare_embedded_stop().await;
        self.stop_embedded_with_plan(plan).await
    }

    /// 按预解析的停服计划停止内嵌 Hub：
    /// - 仅在本次实际发信号停掉运行中 Hub 时返回 `Ok(true)`；
    /// - 早已自行退出返回 `Ok(false)`；
    /// - 路径变更/失配未发信号或进程仍存活返回 `Err(stopped_running=false)`；
    /// - 已实际停掉 Hub 但端口释放超时返回 `Err(stopped_running=true)`，供上层决定重启恢复。
    pub async fn stop_embedded_with_plan(
        &self,
        plan: EmbeddedStopPlan,
    ) -> Result<bool, StopEmbeddedError> {
        let _guard = self.start_lock.lock().await;
        let managed = lock_child(&self.child)
            .map_err(|msg| StopEmbeddedError::new(false, msg))?
            .take();
        let graceful_timeout = self.graceful_stop_timeout();
        let verified_reused = plan.verified_reused;
        let (leftover_child, stop_res) = tokio::task::spawn_blocking(move || {
            let mut skipped_pid = None;
            if let Some(mut child) = managed {
                let child_pid = child.id();
                invalidate_pid_cache(child_pid);
                match terminate_child_gracefully(&mut child, graceful_timeout) {
                    TerminateOutcome::Stopped => return (None, Ok(true)),
                    TerminateOutcome::AlreadyExited => skipped_pid = Some(child_pid),
                    TerminateOutcome::StillAlive | TerminateOutcome::SkippedMismatch => {
                        return (Some(child), Err(StopEmbeddedError::new(false, "托管 Hub 未退出")));
                    }
                }
            }
            let Some(reused) = verified_reused else {
                return (None, Ok(false));
            };
            let VerifiedReused {
                pid,
                expected_canon,
                #[cfg(unix)]
                file_id,
            } = reused;
            if skipped_pid == Some(pid) {
                return (None, Ok(false));
            }
            tracing::info!(pid, path = %expected_canon.display(), "升级前优雅停止复用态内嵌同机 Hub");
            let outcome = terminate_verified_pid(pid, graceful_timeout, || {
                matcher::process_matches_target(
                    pid,
                    &expected_canon,
                    #[cfg(unix)]
                    file_id,
                )
            });
            if outcome != TerminateOutcome::SkippedMismatch {
                invalidate_pid_cache(pid);
            }
            match outcome {
                TerminateOutcome::Stopped => (None, Ok(true)),
                TerminateOutcome::AlreadyExited => (None, Ok(false)),
                TerminateOutcome::SkippedMismatch => (
                    None,
                    Err(StopEmbeddedError::new(
                        false,
                        format!("内嵌 Hub（PID {pid}）路径已变更或无法核验，未发送停机信号"),
                    )),
                ),
                TerminateOutcome::StillAlive => (
                    None,
                    Err(StopEmbeddedError::new(
                        false,
                        format!("内嵌 Hub（PID {pid}）未退出"),
                    )),
                ),
            }
        })
        .await
        .map_err(|err| StopEmbeddedError::new(false, format!("停止内嵌 Hub 的任务失败: {err}")))?;
        if let Some(child) = leftover_child {
            *lock_child(&self.child).map_err(|msg| StopEmbeddedError::new(false, msg))? =
                Some(child);
        }
        let stopped = stop_res?;
        if stopped {
            let target = if plan.target.is_empty() {
                match self.data_dir() {
                    Ok(dir) => proc::read_server(&dir)
                        .await
                        .map(|meta| proc::tcp_target(&meta))
                        .unwrap_or_default(),
                    Err(_) => String::new(),
                }
            } else {
                plan.target
            };
            if !target.is_empty()
                && !proc::wait_port_released(&target, self.port_release_timeout()).await
            {
                return Err(StopEmbeddedError::new(
                    true,
                    format!("内嵌 Hub 端口（{target}）未在超时内释放"),
                ));
            }
        }
        Ok(stopped)
    }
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

/// 优雅停止经自定义校验器确认身份的目标 PID（Unix 先发 `SIGTERM` 等待退出，超时再升级 `SIGKILL`）。
pub(super) fn terminate_verified_pid(
    pid: u32,
    timeout: Duration,
    matches: impl FnMut() -> bool,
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
            matches,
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
pub(super) fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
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
    let program = if PathBuf::from("/bin/kill").is_file() {
        "/bin/kill"
    } else {
        "kill"
    };
    command_ok(program, &[signal, &pid.to_string()])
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

#[cfg(test)]
#[path = "stop_tests.rs"]
mod tests;
