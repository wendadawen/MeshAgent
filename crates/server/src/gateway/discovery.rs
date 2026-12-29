//! 本机服务发现文件 `server.json` 的原子落盘与归属校验清理。

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Mutex;

use crate::ServerError;

const MAX_DISCOVERY_BYTES: u64 = 16 * 1024;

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

    pub(crate) async fn write(
        &self,
        name: &str,
        detached: &Arc<super::DetachedTasks>,
        stop_rx: &tokio::sync::watch::Receiver<bool>,
        cancel_flag: Option<&Arc<AtomicBool>>,
    ) -> Result<(), ServerError> {
        let _guard = self.write_lock.lock().await;
        if *stop_rx.borrow() || cancel_flag.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(ServerError::Runtime(
                "Hub 正在停机，已跳过发现文件写入".into(),
            ));
        }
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
        let stop_check = stop_rx.clone();
        let cancel_check = cancel_flag.map(Arc::clone);
        // 纳入 `detached_tasks` 跟踪并在原子写盘/rename 前二次复核取消标志，杜绝死 PID 覆盖新实例。
        let permit = detached.track();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let is_cancelled = || {
                *stop_check.borrow()
                    || cancel_check
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::Acquire))
            };
            crate::fs_util::write_private_atomic_mkdir_cancellable(&path, &bytes, &is_cancelled)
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

/// 仅当 `server.json` / `activity.json` 为常规单链接文件、大小有界且 `pid` 属于本进程时才清理。
pub(crate) fn remove_discovery_if_owned(path: &Path, pid: u32) {
    let Ok(file) = crate::fs_util::open_regular_readonly(path) else {
        return;
    };
    if file.metadata().is_ok_and(|m| m.len() > MAX_DISCOVERY_BYTES) {
        return;
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_DISCOVERY_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_DISCOVERY_BYTES
    {
        return;
    }
    let owned = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|val| val.get("pid").and_then(serde_json::Value::as_u64))
        == Some(u64::from(pid));
    if owned {
        let _ = crate::fs_util::remove_verified_file(path);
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
        let detached = Arc::new(super::super::DetachedTasks::default());
        let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        discovery
            .write("演示主机", &detached, &stop_rx, None)
            .await?;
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

        let big = dir.join("big.json");
        std::fs::write(
            &big,
            format!(
                r#"{{"pid":42,"pad":"{}"}}"#,
                "a".repeat(MAX_DISCOVERY_BYTES as usize)
            ),
        )?;
        remove_discovery_if_owned(&big, 42);
        assert!(big.exists(), "超限文件不得被读取删除");

        #[cfg(unix)]
        {
            let target = dir.join("real.json");
            std::fs::write(&target, r#"{"pid":42}"#)?;
            let link = dir.join("sym.json");
            std::os::unix::fs::symlink(&target, &link)?;
            remove_discovery_if_owned(&link, 42);
            assert!(link.exists() && target.exists(), "软链不得被删除");

            let fifo = dir.join("pipe.json");
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&fifo)
                    .status()?
                    .success()
            );
            remove_discovery_if_owned(&fifo, 42);
            assert!(fifo.exists(), "FIFO 不得阻塞或被删除");
        }
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
