//! 本机服务发现文件 `server.json` 的原子落盘与归属校验清理。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Mutex;

use crate::ServerError;

/// 判断当前 `mesh-server` 是否由桌面端应用包内嵌拉起（用于区分外部独立 Hub）。
pub(crate) fn is_embedded_hub() -> bool {
    std::env::var("MESHAGENT_EMBEDDED_HUB").is_ok_and(|v| v.trim() == "1")
}

/// 构造 `Discovery` 所需的不可变服务元信息。
pub(crate) struct DiscoveryMeta {
    pub path: PathBuf,
    pub ws_url: String,
    pub listen_addr: String,
    pub node_id: String,
    pub pub_key: String,
    pub pid: u32,
    pub version: String,
    pub embedded: bool,
}

/// 服务发现文件 `server.json`：桌面端据此找到并连接本机 Hub，并核验版本、协议号与内嵌归属。
pub(crate) struct Discovery {
    pub(super) path: PathBuf,
    ws_url: String,
    listen_addr: String,
    node_id: String,
    pub_key: String,
    pid: u32,
    version: String,
    embedded: bool,
    pub(super) write_lock: Mutex<()>,
}

impl Discovery {
    pub(crate) fn new(meta: DiscoveryMeta) -> Self {
        Self {
            path: meta.path,
            ws_url: meta.ws_url,
            listen_addr: meta.listen_addr,
            node_id: meta.node_id,
            pub_key: meta.pub_key,
            pid: meta.pid,
            version: meta.version,
            embedded: meta.embedded,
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
            "version": &self.version,
            "protocol_version": mesh_protocol::PROTOCOL_VERSION,
            "embedded": self.embedded,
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
        let discovery = Discovery::new(DiscoveryMeta {
            path: path.clone(),
            ws_url: "ws://127.0.0.1:39771".into(),
            listen_addr: "127.0.0.1:39771".into(),
            node_id: "node-1".into(),
            pub_key: "pub-1".into(),
            pid: std::process::id(),
            version: "0.10.5".into(),
            embedded: true,
        });
        discovery.write("演示主机").await?;
        let raw = std::fs::read_to_string(&path)?;
        let val: serde_json::Value = serde_json::from_str(&raw)?;
        assert_eq!(val["node_name"], "演示主机");
        assert_eq!(val["pid"], std::process::id());
        assert_eq!(val["version"], "0.10.5");
        assert_eq!(
            val["protocol_version"],
            u64::from(mesh_protocol::PROTOCOL_VERSION)
        );
        assert_eq!(val["embedded"], true);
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
