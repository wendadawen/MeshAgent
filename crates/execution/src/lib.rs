//! Agent 与 Hub 托管命令的进程底座：统一提供 PATH 补全、独立进程组命令构造与子进程树回收。

mod proc_ops;
mod search_path;
#[cfg(unix)]
mod tree;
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

/// 返回当前 Unix 平台/架构的 `O_NOFOLLOW | O_NONBLOCK` 标志（单一真源取自 `nix`，避免手工架构常量表）。
#[cfg(unix)]
pub fn safe_read_open_flags() -> i32 {
    use nix::fcntl::OFlag;
    (OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits()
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
        let flags = safe_read_open_flags();
        assert_ne!(flags & OFlag::O_NOFOLLOW.bits(), 0);
        assert_ne!(flags & OFlag::O_NONBLOCK.bits(), 0);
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
