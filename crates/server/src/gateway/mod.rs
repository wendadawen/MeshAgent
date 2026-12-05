//! 客户端网络入口层：承接传输连接、鉴权配对、指令分发与实时事件推送。

pub mod auth;
pub mod router;
pub mod stream;

use std::path::PathBuf;
use std::sync::Arc;

use mesh_protocol::ServerInfo;
use mesh_providers::ProviderRegistry;
use mesh_transport::{Listener, Transport, TransportError};
use tokio::sync::oneshot;

use crate::gateway::auth::AuthService;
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
    pub info: ServerInfo,
    pub lan_addrs: Vec<String>,
}

struct DiscoveryFile(PathBuf);

impl Drop for DiscoveryFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 绑定监听、写入服务发现文件，并在后台接受连接。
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
    let auth = AuthService::open(Arc::clone(&store), &data_dir, &node_name).await?;
    let local_token = auth.local_token().to_owned();
    let info = ServerInfo {
        node_id: auth.node_id().to_owned(),
        name: node_name,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        platform: std::env::consts::OS.to_owned(),
    };
    let listener = transport
        .listen(&bind_addr)
        .await
        .map_err(|err| ServerError::Transport(err.to_string()))?;
    let listen_addr = listener.local_addr();
    let ws_url = format!("ws://{listen_addr}/ws");
    let discovery = serde_json::json!({
        "ws_url": &ws_url,
        "listen_addr": &listen_addr,
        "node_id": &info.node_id,
        "node_name": &info.name,
        "pid": std::process::id(),
    });
    let discovery_path = data_dir.join("server.json");
    let bytes = serde_json::to_vec_pretty(&discovery)
        .map_err(|err| ServerError::Runtime(err.to_string()))?;
    tokio::fs::write(&discovery_path, bytes)
        .await
        .map_err(|err| ServerError::Runtime(err.to_string()))?;

    let state = Arc::new(AppState {
        sessions: Arc::new(SessionManager::new(Arc::clone(&store), providers.clone())),
        fs,
        providers,
        auth: Arc::new(auth),
        store,
        info: info.clone(),
        lan_addrs: vec![listen_addr.clone()],
    });
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let handle_discovery = discovery_path.clone();
    tokio::spawn(async move {
        let _discovery = DiscoveryFile(discovery_path);
        accept_loop(listener, shutdown_rx, state).await;
    });
    Ok(ServerHandle {
        listen_addr,
        ws_url,
        local_token,
        info,
        shutdown_tx: Some(shutdown_tx),
        discovery_path: Some(handle_discovery),
    })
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
