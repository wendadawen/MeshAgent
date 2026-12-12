//! Agent 与 Hub 托管命令的进程边界。工作目录可以共享，历史读取范围不能从目录推断。

#[cfg(target_os = "macos")]
mod macos;
mod search_path;
mod tree;
pub use search_path::{agent_search_path, tool_search_path};
pub use tree::{Children, terminate};

use mesh_protocol::ProviderKind;
use std::io;
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// 由 Hub 根据已加载的会话创建，不接受工具参数提供的归属或路径。
#[derive(Debug, Clone)]
pub struct SessionScope {
    data_dir: PathBuf,
    session_id: String,
}

impl SessionScope {
    pub fn new(data_dir: &Path, session_id: &str) -> io::Result<Self> {
        if session_id.is_empty()
            || !session_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "会话编号不是有效的单级目录名",
            ));
        }
        Ok(Self {
            data_dir: data_dir.to_owned(),
            session_id: session_id.to_owned(),
        })
    }

    /// 所有携带用户指令的进程都从此处创建；仅探测版本与模型的进程不属于会话。
    pub fn agent(
        &self,
        bin: &Path,
        cwd: &Path,
        provider: ProviderKind,
        external_id: Option<&str>,
    ) -> io::Result<Command> {
        self.command(bin, cwd, Some((provider, external_id)))
    }

    pub fn background(&self, bin: &Path, cwd: &Path) -> io::Result<Command> {
        let mut cmd = self.command(bin, cwd, None)?;
        if let Some(path) = tool_search_path() {
            cmd.env("PATH", path);
        }
        Ok(cmd)
    }

    fn command(
        &self,
        bin: &Path,
        cwd: &Path,
        agent: Option<(ProviderKind, Option<&str>)>,
    ) -> io::Result<Command> {
        #[cfg(target_os = "macos")]
        let mut cmd = macos::command(self, bin, cwd, agent)?;
        #[cfg(not(target_os = "macos"))]
        let mut cmd = {
            // 非 macOS 的启动路径尚无同等级文件隔离，不能把独立进程组当作隔离验收。
            let _ = agent;
            Command::new(bin)
        };
        cmd.current_dir(cwd).kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        Ok(cmd)
    }

    pub fn session_dir(&self) -> PathBuf {
        self.data_dir.join("sessions").join(&self.session_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_is_never_derived_from_a_client_path() -> io::Result<()> {
        let data = Path::new("hub");
        for bad in [
            "",
            ".",
            "..",
            "other/session",
            "../db",
            "/tmp",
            "a\\b",
            "x\n",
        ] {
            assert!(SessionScope::new(data, bad).is_err());
        }
        assert_eq!(
            SessionScope::new(data, "s-1")?.session_dir(),
            data.join("sessions").join("s-1")
        );
        Ok(())
    }
}
