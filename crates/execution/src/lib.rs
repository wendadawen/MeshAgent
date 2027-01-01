//! Agent 与 Hub 托管命令的进程底座：统一提供 PATH 补全、独立进程组命令构造与子进程树回收。

mod proc_ops;
mod search_path;
#[cfg(unix)]
mod tree;
#[cfg(any(unix, test))]
mod tree_index;
mod verified_kill;

#[cfg(not(unix))]
mod tree {
    use std::time::Duration;
    use tokio::process::Child;
    use tokio::time::timeout;

    /// 非 Unix 平台的空进程树快照占位（不执行 `/bin/ps` 枚举）。
    ///
    /// 当前仅支持 Unix 整树回收；若后续启用 Windows 构建目标，需接入 Job Object（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`）。
    pub struct Children;

    impl Children {
        pub async fn capture(_pid: Option<u32>) -> Option<Self> {
            None
        }

        pub async fn capture_turn(_pid: Option<u32>, _previous: Option<&Self>) -> Option<Self> {
            None
        }

        pub async fn since(&self) -> Option<Self> {
            None
        }

        pub async fn reap(self) {}
    }

    /// 终止子进程并做有界等待。
    pub async fn terminate(child: &mut Child) {
        let _ = child.start_kill();
        let _ = timeout(Duration::from_secs(2), child.wait()).await;
    }

    /// 停机时忽略进程树快照，直接终止根子进程并做有界等待。
    pub async fn terminate_with_turn(child: &mut Child, _before: Option<&Children>) {
        terminate(child).await;
    }
}

use std::path::Path;
use tokio::process::Command;

pub use proc_ops::{
    ProcessSignal, ProcessSnapshot, collect_ancestors, current_effective_uid, is_process_alive,
    is_same_group, kill_group, kill_pid, kill_process_group_now, parse_process_snapshot,
    process_identity, snapshot_processes, start_identity,
};
pub use search_path::{
    agent_search_path, find_binary, find_binary_in_path, is_executable, tool_search_path,
};
pub use tree::{Children, terminate, terminate_with_turn};
pub use verified_kill::kill_process_tree_verified;

/// 返回当前 Unix 平台/架构的 `O_NOFOLLOW` 标志（单一真源取自 `nix`，避免手工架构常量表）。
#[cfg(unix)]
pub fn no_follow_open_flag() -> i32 {
    nix::fcntl::OFlag::O_NOFOLLOW.bits()
}

/// 返回当前 Unix 平台/架构的 `O_NOFOLLOW | O_NONBLOCK` 标志（单一真源取自 `nix`，避免手工架构常量表）。
#[cfg(unix)]
pub fn safe_read_open_flags() -> i32 {
    no_follow_open_flag() | nix::fcntl::OFlag::O_NONBLOCK.bits()
}

/// 返回含系统休眠时间的单调时钟毫秒数（macOS `CLOCK_MONOTONIC` / Linux `CLOCK_BOOTTIME`），零 `unsafe`、无子进程开销。
pub fn monotonic_boottime_ms() -> Option<u64> {
    #[cfg(target_os = "macos")]
    let clock = nix::time::ClockId::CLOCK_MONOTONIC;
    #[cfg(target_os = "linux")]
    let clock = nix::time::ClockId::CLOCK_BOOTTIME;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let ts = nix::time::clock_gettime(clock).ok()?;
        let secs = u64::try_from(ts.tv_sec()).ok()?;
        let nanos = u64::try_from(ts.tv_nsec()).ok()?;
        secs.checked_mul(1000)?.checked_add(nanos / 1_000_000)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// 查询独立进程组是否仍有存活成员（Unix 基于 `killpg(pgid, 0)`，`EPERM` 视为存活，`ESRCH` 返回 `false`）。
pub fn is_process_group_alive(pgid: u32) -> bool {
    #[cfg(unix)]
    {
        if !proc_ops::is_valid_user_pid(pgid) {
            return false;
        }
        use nix::{errno::Errno, sys::signal::killpg, unistd::Pid};
        matches!(
            killpg(Pid::from_raw(pgid as i32), None),
            Ok(()) | Err(Errno::EPERM)
        )
    }
    #[cfg(not(unix))]
    {
        let _ = pgid;
        false
    }
}

/// 基于轻量全机进程快照收集指定已回收组长 `leader_pid` 未复用进程组的遗留后代 `(pid, started)`。
///
/// 先通过 `killpg(leader_pid, 0)` 快速判定，返回 `ESRCH` 时直接跳过全机 `ps` 枚举。
pub async fn snapshot_group_descendants_lite(leader_pid: u32) -> Vec<(u32, String)> {
    #[cfg(unix)]
    {
        if !proc_ops::is_valid_user_pid(leader_pid) || !is_process_group_alive(leader_pid) {
            return Vec::new();
        }
        let Some(rows) = proc_ops::snapshot_process_records().await else {
            return Vec::new();
        };
        collect_unreused_group_descendants(leader_pid, &rows)
    }
    #[cfg(not(unix))]
    {
        let _ = leader_pid;
        Vec::new()
    }
}

#[cfg(unix)]
fn collect_unreused_group_descendants(
    leader_pid: u32,
    rows: &[proc_ops::ProcessRecord],
) -> Vec<(u32, String)> {
    if rows.iter().any(|row| row.pid == leader_pid) {
        return Vec::new();
    }
    let mut selected = std::collections::HashSet::new();
    let mut out = Vec::new();
    for row in rows {
        if !row.zombie && row.pgid == leader_pid && selected.insert(row.pid) {
            out.push((row.pid, row.started.clone()));
        }
    }
    let mut cursor = 0usize;
    while cursor < out.len() {
        let parent_pid = out[cursor].0;
        cursor += 1;
        for row in rows {
            if !row.zombie && row.ppid == parent_pid && selected.insert(row.pid) {
                out.push((row.pid, row.started.clone()));
            }
        }
    }
    out
}

/// 批量查询多个进程的 `(pgid, started)` 存活身份（自动过滤僵尸态；Linux 读 `/proc`，macOS 单次 `ps -p`）。
pub async fn batch_process_identities(
    pids: &[u32],
) -> std::collections::HashMap<u32, (u32, String)> {
    let mut out = std::collections::HashMap::new();
    #[cfg(unix)]
    {
        let valid: Vec<u32> = pids
            .iter()
            .copied()
            .filter(|&p| proc_ops::is_valid_user_pid(p))
            .collect();
        if valid.is_empty() {
            return out;
        }
        #[cfg(target_os = "linux")]
        {
            let mut unresolved = Vec::new();
            for pid in valid {
                if let Some(rec) = proc_ops::read_linux_proc_stat(pid) {
                    if !rec.zombie {
                        out.insert(pid, (rec.pgid, rec.started));
                    }
                } else {
                    unresolved.push(pid);
                }
            }
            if unresolved.is_empty() {
                return out;
            }
            let pid_list = unresolved
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            if let Some(text) =
                proc_ops::query_ps(&["-o", "pid=,ppid=,pgid=,stat=,lstart=", "-p", &pid_list]).await
            {
                for rec in proc_ops::parse_process_records_with_stat(&text) {
                    if !rec.zombie {
                        out.insert(rec.pid, (rec.pgid, rec.started));
                    }
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let pid_list = valid
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            if let Some(text) =
                proc_ops::query_ps(&["-o", "pid=,ppid=,pgid=,stat=,lstart=", "-p", &pid_list]).await
            {
                for rec in proc_ops::parse_process_records_with_stat(&text) {
                    if !rec.zombie {
                        out.insert(rec.pid, (rec.pgid, rec.started));
                    }
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = pids;
    out
}

/// 提升进程可打开文件描述符软上限，避免 macOS GUI 启动默认 256 限制导致多会话或并发测试报 EMFILE。
pub fn raise_nofile_limit() {
    #[cfg(unix)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            use nix::sys::resource::{Resource, getrlimit, setrlimit};
            let Ok((soft, hard)) = getrlimit(Resource::RLIMIT_NOFILE) else {
                return;
            };
            for target in [8192, 4096, 2048, 1024] {
                let desired = target.min(hard);
                if soft >= desired {
                    return;
                }
                if setrlimit(Resource::RLIMIT_NOFILE, desired, hard).is_ok() {
                    return;
                }
            }
        });
    }
}

/// 构造独立进程组的 Agent / 子进程命令（drop 时自动终止 direct child，Unix 独立进程组便于整树回收）。
///
/// 注意：Tokio 的 `kill_on_drop(true)` 仅向直接子进程 PID 发 `SIGKILL`，不会向 `-pgid` 进程组发信号。
/// 若在 `spawn()` 后至交由任务回收/入表前存在 `.await` 取消点，请同时绑定 [`ProcessGroupGuard`] 并在交接后 `disarm()`。
pub fn agent_command(bin: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.current_dir(cwd).kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

/// 独立进程组同步回收守卫：在 `Drop` 时向 `-pgid` 发送 `SIGKILL`，防止启动入表前 Future 被取消导致孤儿孙进程泄漏。
///
/// 当子进程所有权成功交接给长期回收任务或确认已退出时，调用 [`Self::disarm`] 解除守卫。
pub struct ProcessGroupGuard {
    pgid: Option<u32>,
}

impl ProcessGroupGuard {
    /// 绑定独立进程组组长 PID（自动过滤非法/系统关键 PID）。
    pub fn new(pid: Option<u32>) -> Self {
        Self {
            pgid: pid.filter(|&p| proc_ops::is_valid_user_pid(p)),
        }
    }

    /// 解除守卫并返回原绑定的 PGID，不再在 `Drop` 时发送组信号。
    pub fn disarm(&mut self) -> Option<u32> {
        self.pgid.take()
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            kill_process_group_now(pgid);
        }
    }
}

/// 构造后台托管命令（独立进程组并补齐工具 PATH）。
pub fn background_command(bin: &Path, cwd: &Path) -> Command {
    let mut cmd = agent_command(bin, cwd);
    if let Some(path) = tool_search_path() {
        cmd.env("PATH", path);
    }
    cmd
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn collect_unreused_group_descendants_skips_when_leader_pid_is_reused() {
        let rows = proc_ops::parse_process_records_with_stat(
            "500 1 999 S Sat Dec 5 13:34:05 2026\n\
         501 1 500 S Sat Dec 5 13:34:05 2026\n",
        );
        assert!(
            collect_unreused_group_descendants(500, &rows).is_empty(),
            "快照中存在 pid == leader_pid 说明已被复用，绝不能查杀"
        );

        let unreused = proc_ops::parse_process_records_with_stat(
            "501 1 500 S Sat Dec 5 13:34:05 2026\n\
         503 1 500 Z Sat Dec 5 13:34:05 2026\n\
         502 501 502 S Sat Dec 5 13:34:06 2026\n\
         600 1 600 S Sat Dec 5 13:34:06 2026\n",
        );
        assert_eq!(
            collect_unreused_group_descendants(500, &unreused),
            vec![
                (501, "Sat Dec 5 13:34:05 2026".to_owned()),
                (502, "Sat Dec 5 13:34:06 2026".to_owned()),
            ]
        );
    }

    #[test]
    fn raise_nofile_limit_lifts_low_macos_gui_soft_limit() -> Result<(), Box<dyn std::error::Error>>
    {
        use nix::sys::resource::{Resource, getrlimit};
        raise_nofile_limit();
        let (soft, hard) = getrlimit(Resource::RLIMIT_NOFILE)?;
        assert!(soft >= hard.min(1024));
        Ok(())
    }

    #[test]
    fn safe_read_open_flags_include_nofollow_and_nonblock() {
        use nix::fcntl::OFlag;
        assert_eq!(no_follow_open_flag(), OFlag::O_NOFOLLOW.bits());
        let flags = safe_read_open_flags();
        assert_ne!(flags & OFlag::O_NOFOLLOW.bits(), 0);
        assert_ne!(flags & OFlag::O_NONBLOCK.bits(), 0);
    }

    #[test]
    fn monotonic_boottime_and_group_probe_work() {
        let t1 = monotonic_boottime_ms().expect("unix 单调开机时钟应可用");
        let t2 = monotonic_boottime_ms().expect("二次读取应成功");
        assert!(t2 >= t1);
        assert!(!is_process_group_alive(0));
        assert!(!is_process_group_alive(1));
    }

    #[tokio::test]
    async fn process_group_guard_kills_grandchild_on_drop_and_respects_disarm() -> Result<(), String>
    {
        use std::process::Stdio;
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt, BufReader};

        let script = r#"
            exec 3<&0
            /bin/cat <&3 >/dev/null &
            echo "GRAND $!"
            wait
        "#;
        let mut child = agent_command(Path::new("/bin/sh"), Path::new("."))
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("启动测试进程组失败: {e}"))?;
        let _stdin_keepalive = child.stdin.take();
        let guard = ProcessGroupGuard::new(child.id());
        let stdout = child.stdout.take().ok_or("缺少 stdout")?;
        let mut lines = BufReader::new(stdout).lines();
        let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .map_err(|_| "等待 GRAND PID 超时".to_owned())?
            .map_err(|e| e.to_string())?
            .ok_or("stdout 提前结束")?;
        let grand_pid: u32 = line
            .strip_prefix("GRAND ")
            .ok_or_else(|| format!("非预期输出: {line}"))?
            .trim()
            .parse()
            .map_err(|_| format!("解析 GRAND PID 失败: {line}"))?;
        assert!(process_identity(grand_pid).await.is_some());

        // 模拟启动入表前 Future 被取消：Drop 守卫与 child 后，同组孙进程必须被同步清理。
        drop(guard);
        drop(child);

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if process_identity(grand_pid).await.is_none() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| format!("ProcessGroupGuard drop 后孙进程 {grand_pid} 泄漏存活"))?;

        // 验证 disarm 后不会再误杀进程组。
        let mut guard2 = ProcessGroupGuard::new(Some(1));
        assert_eq!(guard2.disarm(), None);
        let mut guard3 = ProcessGroupGuard::new(Some(424242));
        assert_eq!(guard3.disarm(), Some(424242));
        Ok(())
    }
}
