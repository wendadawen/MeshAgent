//! 客户端网络入口层：承接传输连接、鉴权配对、指令分发与实时事件推送。

pub mod auth;
pub mod router;
pub(crate) mod settings;
pub mod stream;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mesh_protocol::ServerInfo;
use mesh_providers::ProviderRegistry;
use mesh_transport::{Listener, Transport, TransportError, lan_url};
use tokio::sync::{Notify, oneshot};

use crate::gateway::auth::AuthService;
use crate::gateway::settings::SettingsService;
use crate::sessions::SessionManager;
use crate::storage::Store;
use crate::workspace::FileSystem;
use crate::{ServerError, ServerHandle};

/// 网关启动配置。
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub bind_addr: String,
    pub data_dir: PathBuf,
    pub node_name: String,
}

pub(crate) struct AppState {
    pub sessions: Arc<SessionManager>,
    pub fs: Arc<dyn FileSystem>,
    pub providers: Arc<ProviderRegistry>,
    pub auth: Arc<AuthService>,
    pub store: Arc<dyn Store>,
    pub settings: SettingsService,
    pub discovery: Discovery,
    pub info: ServerInfo,
    pub lan_addrs: Vec<String>,
    /// 管理员 Link 发出「停止 Hub」时通知进程入口走优雅停机。
    pub stop_request: Arc<Notify>,
}

impl AppState {
    /// 节点信息（名称以 Hub 设置中的当前值为准）。
    pub async fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: self.settings.get().await.name,
            ..self.info.clone()
        }
    }
}

/// 服务发现文件 `server.json`：桌面端据此找到并连接本机 Hub。
pub(crate) struct Discovery {
    path: PathBuf,
    ws_url: String,
    listen_addr: String,
    node_id: String,
    pid: u32,
}

impl Discovery {
    pub(crate) async fn write(&self, name: &str) -> Result<(), ServerError> {
        let value = serde_json::json!({
            "ws_url": &self.ws_url,
            "listen_addr": &self.listen_addr,
            "node_id": &self.node_id,
            "node_name": name,
            "pid": self.pid,
        });
        write_atomic(&self.path, &value, self.pid).await
    }
}

struct DiscoveryFile {
    path: PathBuf,
    pid: u32,
}

impl Drop for DiscoveryFile {
    fn drop(&mut self) {
        remove_discovery_if_owned(&self.path, self.pid);
    }
}

/// 仅当 `server.json` 中的 `pid` 仍属于本进程时才清理，防止旧实例误删新实例的发现文件。
pub(crate) fn remove_discovery_if_owned(path: &Path, pid: u32) {
    let owned = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|val| val.get("pid").and_then(serde_json::Value::as_u64))
        .is_none_or(|recorded| recorded == u64::from(pid));
    if owned {
        let _ = std::fs::remove_file(path);
    }
}

/// 绑定监听、原子写入服务发现文件，并在后台接受连接。
pub async fn serve(
    config: GatewayConfig,
    transport: Arc<dyn Transport>,
    store: Arc<dyn Store>,
    fs: Arc<dyn FileSystem>,
    providers: Arc<ProviderRegistry>,
) -> Result<ServerHandle, ServerError> {
    let GatewayConfig {
        bind_addr,
        data_dir,
        node_name,
    } = config;
    let auth = AuthService::open(Arc::clone(&store), &data_dir).await?;
    let settings = SettingsService::load(Arc::clone(&store), node_name)
        .await
        .map_err(|err| ServerError::Storage(err.to_string()))?;
    let current = settings.get().await;
    let info = ServerInfo {
        node_id: auth.node_id().to_owned(),
        name: current.name.clone(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        platform: std::env::consts::OS.to_owned(),
    };
    let listener = transport
        .listen(&bind_addr)
        .await
        .map_err(|err| ServerError::Transport(err.to_string()))?;
    let listen_addr = listener.local_addr();
    let ws_url = lan_url(&listen_addr);
    let lan_addrs = vec![listen_addr.clone()];
    auth.issue_first_code(&current.name, &lan_addrs).await?;
    let pid = std::process::id();
    let discovery_path = data_dir.join("server.json");
    let discovery = Discovery {
        path: discovery_path.clone(),
        ws_url: ws_url.clone(),
        listen_addr: listen_addr.clone(),
        node_id: info.node_id.clone(),
        pid,
    };
    discovery.write(&current.name).await?;

    let sessions = Arc::new(SessionManager::new(
        Arc::clone(&store),
        providers.clone(),
        data_dir,
    ));
    sessions.set_idle_minutes(current.idle_minutes);
    let stop_request = Arc::new(Notify::new());
    let state = Arc::new(AppState {
        sessions,
        fs,
        providers,
        auth: Arc::new(auth),
        store,
        settings,
        discovery,
        info: info.clone(),
        lan_addrs,
        stop_request: Arc::clone(&stop_request),
    });
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();
    let handle_discovery = discovery_path.clone();
    tokio::spawn(async move {
        let _discovery = DiscoveryFile {
            path: discovery_path,
            pid,
        };
        accept_loop(listener, shutdown_rx, Arc::clone(&state)).await;
        state.sessions.shutdown_all().await;
        let _ = done_tx.send(());
    });
    Ok(ServerHandle {
        listen_addr,
        ws_url,
        info,
        stop_request,
        shutdown_tx: Some(shutdown_tx),
        done_rx: Some(done_rx),
        discovery_path: Some(handle_discovery),
        pid,
    })
}

async fn write_atomic(
    path: &Path,
    value: &serde_json::Value,
    pid: u32,
) -> Result<(), ServerError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| ServerError::Runtime(err.to_string()))?;
    let tmp = path.with_extension(format!("json.tmp.{pid}"));
    tokio::fs::write(&tmp, bytes)
        .await
        .map_err(|err| ServerError::Runtime(err.to_string()))?;
    tokio::fs::rename(&tmp, path)
        .await
        .map_err(|err| ServerError::Runtime(err.to_string()))
}

async fn accept_loop(
    listener: Box<dyn Listener>,
    shutdown: oneshot::Receiver<()>,
    state: Arc<AppState>,
) {
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = shutdown.as_mut() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok(channel) => {
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            stream::handle_connection(channel, state).await;
                        });
                    }
                    Err(TransportError::Closed) => break,
                    Err(err) => {
                        tracing::warn!("接受连接暂遇错误，继续保持监听: {err}");
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_cleanup_only_removes_owned_pid() -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!("mesh-disc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join("server.json");
        std::fs::write(&path, r#"{"pid": 999999}"#).map_err(|e| e.to_string())?;
        // 非本进程写入的 server.json 不能被误删。
        remove_discovery_if_owned(&path, 123456);
        assert!(path.exists());
        // 属于本进程的 server.json 应立即删除。
        remove_discovery_if_owned(&path, 999999);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
