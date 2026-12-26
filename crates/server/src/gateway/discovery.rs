//! 本机服务发现文件 `server.json` 的原子落盘与归属校验清理。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Mutex;

use crate::ServerError;

/// 服务发现文件 `server.json`：桌面端据此找到并连接本机 Hub。
pub(crate) struct Discovery {
    pub(super) path: PathBuf,
    ws_url: String,
    listen_addr: String,
    node_id: String,
    pub_key: String,
    pid: u32,
    pub(super) write_lock: Mutex<()>,
}

impl Discovery {
    pub(crate) fn new(
        path: PathBuf,
        ws_url: String,
        listen_addr: String,
        node_id: String,
        pub_key: String,
        pid: u32,
    ) -> Self {
        Self {
            path,
            ws_url,
            listen_addr,
            node_id,
            pub_key,
            pid,
            write_lock: Mutex::new(()),
        }
    }

    pub(crate) async fn write(&self, name: &str) -> Result<(), ServerError> {
        let _guard = self.write_lock.lock().await;
        let value = serde_json::json!({
            "ws_url": &self.ws_url,
            "listen_addr": &self.listen_addr,
            "node_id": &self.node_id,
            "node_name": name,
            "pub_key": &self.pub_key,
            "pid": self.pid,
        });
        let bytes = serde_json::to_vec_pretty(&value)
            .map_err(|err| ServerError::Runtime(err.to_string()))?;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            crate::fs_util::write_private_atomic_mkdir(&path, &bytes)
        })
        .await
        .map_err(|err| ServerError::Runtime(err.to_string()))?
        .map_err(|err| ServerError::Runtime(err.to_string()))
    }
}

pub(crate) struct DiscoveryFile {
    pub(crate) path: PathBuf,
    pub(crate) pid: u32,
    pub(crate) done: Arc<AtomicBool>,
}

impl Drop for DiscoveryFile {
    fn drop(&mut self) {
        if !self.done.swap(true, Ordering::SeqCst) {
            remove_discovery_if_owned(&self.path, self.pid);
        }
    }
}

/// 仅当 `server.json` 中的 `pid` 仍属于本进程时才清理，防止旧实例误删新实例的发现文件。
pub(crate) fn remove_discovery_if_owned(path: &Path, pid: u32) {
    // 必须明确读出合法 JSON 且 `pid` 与当前进程一致才删除，避免误删他进程损坏或缺失 pid 的发现文件。
    let owned = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|val| val.get("pid").and_then(serde_json::Value::as_u64))
        == Some(u64::from(pid));
    if owned {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn discovery_write_persists_valid_private_json_atomically()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("mesh-discovery-{}", uuid::Uuid::new_v4()));
        let path = dir.join("server.json");
        let discovery = Discovery::new(
            path.clone(),
            "ws://127.0.0.1:39771".into(),
            "127.0.0.1:39771".into(),
            "node-1".into(),
            "pub-1".into(),
            std::process::id(),
        );
        discovery.write("演示主机").await?;
        let raw = std::fs::read_to_string(&path)?;
        let val: serde_json::Value = serde_json::from_str(&raw)?;
        assert_eq!(val["node_name"], "演示主机");
        assert_eq!(val["pid"], std::process::id());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&path)?.permissions().mode() & 0o777,
                0o600
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn remove_discovery_if_owned_preserves_invalid_or_pidless_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("mesh-disc-own-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let bad = dir.join("bad.json");
        std::fs::write(&bad, "{not-json")?;
        remove_discovery_if_owned(&bad, 42);
        assert!(bad.exists(), "损坏 JSON 发现文件不得被误删");

        let no_pid = dir.join("nopid.json");
        std::fs::write(&no_pid, r#"{"node_name":"other"}"#)?;
        remove_discovery_if_owned(&no_pid, 42);
        assert!(no_pid.exists(), "缺 pid 发现文件不得被误删");

        let own = dir.join("own.json");
        std::fs::write(&own, r#"{"pid":42}"#)?;
        remove_discovery_if_owned(&own, 42);
        assert!(!own.exists(), "同 pid 发现文件应被清理");
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
