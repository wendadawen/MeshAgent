//! 同机 Hub 本机配对凭据包读取（校验 `runtime/local-pair.secret` 非软链与回环 WebSocket 地址）。

use std::net::SocketAddr;
use std::path::Path;

use super::{LocalHub, proc};

const LOCAL_PAIR_SECRET_REL_PATH: &str = "runtime/local-pair.secret";
const MAX_LOCAL_PAIR_SECRET_BYTES: u64 = 1024;
const DEFAULT_LOCAL_HUB_NAME: &str = "本机 Hub";

/// 本机回环一键直连所需的全部已核验信息（绝不透出给前端）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalPairBundle {
    pub node_id: String,
    pub name: String,
    pub pub_key: String,
    pub lan_url: String,
    pub secret: String,
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// 仅当服务发现地址指向真实回环 IP 且端口非零时返回 `ws://<loopback>:<port>/ws`。
fn local_ws_url(meta: &proc::ServerFile) -> Option<String> {
    let target = proc::tcp_target(meta);
    let addr = target.parse::<SocketAddr>().ok()?;
    if addr.port() == 0 || !addr.ip().to_canonical().is_loopback() {
        return None;
    }
    Some(format!("ws://{addr}/ws"))
}

fn build_bundle(meta: &proc::ServerFile, secret: String) -> Option<LocalPairBundle> {
    let node_id = non_empty_trimmed(meta.node_id.as_deref())?;
    let pub_key = non_empty_trimmed(meta.pub_key.as_deref())?;
    let lan_url = local_ws_url(meta)?;
    let secret = non_empty_trimmed(Some(&secret))?;
    let name = non_empty_trimmed(meta.node_name.as_deref())
        .unwrap_or_else(|| DEFAULT_LOCAL_HUB_NAME.to_owned());
    Some(LocalPairBundle {
        node_id,
        name,
        pub_key,
        lan_url,
        secret,
    })
}

pub(super) fn read_local_pair_secret_blocking(dir: &Path) -> Option<String> {
    if proc::dir_is_symlink(dir) || proc::dir_is_symlink(&dir.join("runtime")) {
        return None;
    }
    let text = proc::read_regular_file_capped(
        &dir.join(LOCAL_PAIR_SECRET_REL_PATH),
        MAX_LOCAL_PAIR_SECRET_BYTES,
    )
    .ok()?;
    non_empty_trimmed(Some(&text))
}

pub(super) fn quick_connect_from_meta(
    meta: &proc::ServerFile,
    secret: Option<String>,
) -> (Option<String>, bool) {
    let node_id = non_empty_trimmed(meta.node_id.as_deref());
    let can_quick_connect = secret.is_some_and(|sec| build_bundle(meta, sec).is_some());
    (node_id, can_quick_connect)
}

/// 安全读取 `data_dir/runtime/local-pair.secret`，拒绝软链目录、软链文件与超限文件。
pub(super) async fn read_local_pair_secret(dir: &Path) -> Option<String> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || read_local_pair_secret_blocking(&dir))
        .await
        .ok()
        .flatten()
}

impl LocalHub {
    /// 读取当前运行中同机 Hub 的 `node_id` 以及是否具备免配对码一键直连条件。
    #[cfg(test)]
    pub(super) async fn quick_connect_info(&self, running: bool) -> (Option<String>, bool) {
        if !running {
            return (None, false);
        }
        let Ok(dir) = self.data_dir() else {
            return (None, false);
        };
        let Some(meta) = proc::read_server(&dir).await else {
            return (None, false);
        };
        quick_connect_from_meta(&meta, read_local_pair_secret(&dir).await)
    }

    /// 校验本机 Hub 在线并读取一键直连所需的完整凭据包（含 `node_id`、`pub_key`、回环 URL 与私钥）。
    pub async fn read_local_pair_bundle(&self) -> Result<LocalPairBundle, String> {
        let dir = self.data_dir()?;
        let meta = proc::read_ready_server(
            &dir,
            self.options.server_bin.as_deref(),
            self.peek_managed_pid(),
        )
        .await
        .ok_or_else(|| "本机 Hub 未在运行".to_owned())?;
        let secret = read_local_pair_secret(&dir)
            .await
            .ok_or_else(|| "未找到可用的本机配对密钥".to_owned())?;
        build_bundle(&meta, secret)
            .ok_or_else(|| "本机 Hub 发现信息不完整或监听地址非回环".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_hub::LocalHubOptions;

    fn write_server_json(dir: &Path, listen_addr: &str, pid: u32) -> Result<(), String> {
        let content = serde_json::json!({
            "ws_url": format!("ws://{listen_addr}/ws"),
            "listen_addr": listen_addr,
            "node_id": "local-node-1",
            "node_name": "开发机 Hub",
            "pub_key": "pub-b64",
            "pid": pid,
        });
        std::fs::write(dir.join("server.json"), content.to_string()).map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn read_local_pair_bundle_validates_fields_loopback_and_symlinks() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let outside = tempfile::tempdir().map_err(|e| e.to_string())?;
        let current_exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let hub = LocalHub::with_options(LocalHubOptions {
            data_dir: Some(dir.path().to_path_buf()),
            server_bin: Some(current_exe),
            ..Default::default()
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        write_server_json(dir.path(), &addr.to_string(), std::process::id())?;

        // 缺少 secret 时不可一键直连。
        let (node_id, can_quick) = hub.quick_connect_info(true).await;
        assert_eq!(node_id.as_deref(), Some("local-node-1"));
        assert!(!can_quick);
        assert!(hub.read_local_pair_bundle().await.is_err());

        // 正常写入 runtime/local-pair.secret 后成功读取完整 bundle。
        let rt = dir.path().join("runtime");
        std::fs::create_dir_all(&rt).map_err(|e| e.to_string())?;
        std::fs::write(rt.join("local-pair.secret"), "  secret-xyz \n")
            .map_err(|e| e.to_string())?;
        let bundle = hub.read_local_pair_bundle().await?;
        assert_eq!(bundle.node_id, "local-node-1");
        assert_eq!(bundle.name, "开发机 Hub");
        assert_eq!(bundle.pub_key, "pub-b64");
        assert_eq!(bundle.lan_url, format!("ws://{addr}/ws"));
        assert_eq!(bundle.secret, "secret-xyz");
        assert!(hub.quick_connect_info(true).await.1);

        // 缺失 node_name 时兜底为 "本机 Hub"。
        let no_name = serde_json::json!({
            "ws_url": format!("ws://{addr}/ws"),
            "listen_addr": addr.to_string(),
            "node_id": "local-node-1",
            "pub_key": "pub-b64",
            "pid": std::process::id(),
        });
        std::fs::write(dir.path().join("server.json"), no_name.to_string())
            .map_err(|e| e.to_string())?;
        assert_eq!(hub.read_local_pair_bundle().await?.name, "本机 Hub");

        // 非回环监听地址必须被拒绝。
        let meta: proc::ServerFile = serde_json::from_value(serde_json::json!({
            "node_id": "n",
            "pub_key": "k",
            "pid": 1,
            "ws_url": "ws://10.0.0.2:39771/ws",
            "listen_addr": "10.0.0.2:39771",
        }))
        .map_err(|e| e.to_string())?;
        assert!(build_bundle(&meta, "sec".into()).is_none());

        // 软链 secret 文件与软链 runtime 目录均必须拒绝。
        #[cfg(unix)]
        {
            let ext_secret = outside.path().join("ext.secret");
            std::fs::write(&ext_secret, "leaked").map_err(|e| e.to_string())?;
            let secret_path = rt.join("local-pair.secret");
            std::fs::remove_file(&secret_path).map_err(|e| e.to_string())?;
            std::os::unix::fs::symlink(&ext_secret, &secret_path).map_err(|e| e.to_string())?;
            assert_eq!(read_local_pair_secret(dir.path()).await, None);
            assert!(hub.read_local_pair_bundle().await.is_err());

            std::fs::remove_dir_all(&rt).map_err(|e| e.to_string())?;
            std::os::unix::fs::symlink(outside.path(), &rt).map_err(|e| e.to_string())?;
            assert_eq!(read_local_pair_secret(dir.path()).await, None);
        }
        Ok(())
    }
}
