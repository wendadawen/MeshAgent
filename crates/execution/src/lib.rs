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
    ProcessSignal, ProcessSnapshot, collect_ancestors, is_same_group, kill_group, kill_pid,
    kill_process_group_now, parse_process_snapshot, process_identity, snapshot_processes,
    start_identity,
};
pub use search_path::{
    agent_search_path, find_binary, find_binary_in_path, is_executable, tool_search_path,
};
pub use tree::{Children, terminate, terminate_with_turn};
pub use verified_kill::kill_process_tree_verified;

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

/// 构造独立进程组的 Agent / 子进程命令（drop 时自动终止，Unix 独立进程组便于整树回收）。
pub fn agent_command(bin: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.current_dir(cwd).kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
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
}
