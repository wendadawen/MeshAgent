//! Agent 与 Hub 托管命令的进程边界。工作目录可以共享，历史读取范围不能从目录推断。

use std::io;
use std::path::{Path, PathBuf};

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
