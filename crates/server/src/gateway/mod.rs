//! 客户端网络入口层：承接传输连接、鉴权配对、指令分发与实时事件推送。

pub(crate) mod accounts;
pub mod auth;
mod errors;
pub mod router;
pub(crate) mod settings;
pub mod stream;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mesh_protocol::{Reply, ServerInfo};
use mesh_providers::{EgressResolver, LocalEgressResolver, ProviderRegistry};
use mesh_transport::{
    LanTransport, Listener, NoiseKeypair, Transport, TransportError, WssTransport,
    detect_lan_addrs, lan_url,
};
use tokio::sync::{Mutex, Notify, Semaphore, oneshot, watch};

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

/// 写指令有界幂等缓存（5 分钟窗口 / 最多 256 条），防止弱网重传导致重复建会话或重复发消息。
pub(crate) struct IdempotencyCache {
    entries: Mutex<VecDeque<(String, Instant, Reply)>>,
}

impl IdempotencyCache {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(VecDeque::new()),
        }
    }

    pub(crate) async fn get(&self, key: &str) -> Option<Reply> {
        let mut guard = self.entries.lock().await;
        let now = Instant::now();
        while guard
            .front()
            .is_some_and(|(_, at, _)| now.duration_since(*at) > Duration::from_secs(300))
        {
            guard.pop_front();
        }
        guard
            .iter()
            .find(|(k, _, _)| k == key)
            .map(|(_, _, reply)| reply.clone())
    }

    pub(crate) async fn put(&self, key: String, reply: Reply) {
        let mut guard = self.entries.lock().await;
        if guard.iter().any(|(k, _, _)| k == &key) {
            return;
        }
        if guard.len() >= 256 {
            guard.pop_front();
        }
        guard.push_back((key, Instant::now(), reply));
    }
}

pub(crate) struct AppState {
    pub sessions: Arc<SessionManager>,
    pub fs: Arc<dyn FileSystem>,
    pub providers: Arc<ProviderRegistry>,
    pub egress: Arc<dyn EgressResolver>,
    pub data_dir: PathBuf,
    pub auth: Arc<AuthService>,
    pub store: Arc<dyn Store>,
    pub settings: SettingsService,
    pub discovery: Discovery,
    pub info: ServerInfo,
    pub listen_addr: String,
    /// 管理员 Link 发出「停止 Hub」时通知进程入口走优雅停机。
    pub stop_request: Arc<Notify>,
    /// 未认证连接并发上限，防止未配对连接占满文件描述符。
    pub unauth_conns: Arc<Semaphore>,
    /// 服务停机广播信号，通知所有在途连接立刻结束并取消在途 RPC。
    pub shutdown_rx: watch::Receiver<bool>,
    /// 写指令幂等去重缓存。
    pub idempotency: IdempotencyCache,
}

impl AppState {
    /// 节点信息（名称以 Hub 设置中的当前值为准）。
    pub async fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: self.settings.get().await.name,
            ..self.info.clone()
        }
    }

    /// 实时探测当前可用局域网地址，切换 Wi-Fi 或热点后生成配对码立即生效。
    pub fn lan_addrs(&self) -> Vec<String> {
        detect_lan_addrs(&self.listen_addr)
    }
}

/// 服务发现文件 `server.json`：桌面端据此找到并连接本机 Hub。
pub(crate) struct Discovery {
    path: PathBuf,
    ws_url: String,
    listen_addr: String,
    node_id: String,
    pub_key: String,
    pid: u32,
}

impl Discovery {
    pub(crate) async fn write(&self, name: &str) -> Result<(), ServerError> {
        let value = serde_json::json!({
            "ws_url": &self.ws_url,
            "listen_addr": &self.listen_addr,
            "node_id": &self.node_id,
            "node_name": name,
            "pub_key": &self.pub_key,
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

/// 绑定监听、原子写入服务发现文件，并在后台同时接受局域网与动态 WSS 中继连接。
pub async fn serve(
    config: GatewayConfig,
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
    let keypair = auth.keypair().clone();
    let pub_key = auth.pub_key_base64();
    let settings = SettingsService::load(Arc::clone(&store), node_name)
        .await
        .map_err(|err| ServerError::Storage(err.to_string()))?;
    let relay_rx = settings.subscribe_relay();
    let current = settings.get().await;
    let info = ServerInfo {
        node_id: auth.node_id().to_owned(),
        name: current.name.clone(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        platform: std::env::consts::OS.to_owned(),
    };
    let transport: Arc<dyn Transport> = Arc::new(LanTransport::encrypted(Some(keypair.clone())));
    let listener = transport
        .listen(&bind_addr)
        .await
        .map_err(|err| ServerError::Transport(err.to_string()))?;
    let listen_addr = listener.local_addr();
    let ws_url = lan_url(&local_connect_addr(&listen_addr));
    let lan_addrs = detect_lan_addrs(&listen_addr);
    auth.issue_first_code(&current.name, &lan_addrs, current.relay_url.as_deref())
        .await?;
    let pid = std::process::id();
    let discovery_path = data_dir.join("server.json");
    let discovery = Discovery {
        path: discovery_path.clone(),
        ws_url: ws_url.clone(),
        listen_addr: listen_addr.clone(),
        node_id: info.node_id.clone(),
        pub_key: pub_key.clone(),
        pid,
    };
    discovery.write(&current.name).await?;

    let egress: Arc<dyn EgressResolver> = Arc::new(LocalEgressResolver::new());
    let sessions = Arc::new(SessionManager::with_egress(
        Arc::clone(&store),
        providers.clone(),
        Arc::clone(&egress),
        data_dir.clone(),
    ));
    sessions.set_idle_minutes(current.idle_minutes);
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();
    let (stop_tx, stop_rx) = watch::channel(false);
    let stop_request = Arc::new(Notify::new());
    let state = Arc::new(AppState {
        sessions,
        fs,
        providers,
        egress,
        data_dir,
        auth: Arc::new(auth),
        store,
        settings,
        discovery,
        info: info.clone(),
        listen_addr: listen_addr.clone(),
        stop_request: Arc::clone(&stop_request),
        unauth_conns: Arc::new(Semaphore::new(16)),
        shutdown_rx: stop_rx.clone(),
        idempotency: IdempotencyCache::new(),
    });
    let handle_discovery = discovery_path.clone();
    let relay_node_id = info.node_id.clone();
    tokio::spawn(async move {
        let _discovery = DiscoveryFile {
            path: discovery_path,
            pid,
        };
        let relay_task = tokio::spawn(relay_supervisor(
            relay_rx,
            relay_node_id,
            keypair,
            Arc::clone(&state),
            stop_rx,
        ));
        accept_loop(listener.as_ref(), shutdown_rx, Arc::clone(&state)).await;
        // 先广播停机取消在途连接并封锁新子进程，再释放监听端口与全部会话/代理桥，最后删 `server.json`。
        let _ = stop_tx.send(true);
        drop(listener);
        let _ = relay_task.await;
        state.sessions.shutdown_all().await;
        state.egress.shutdown().await;
        drop(_discovery);
        let _ = done_tx.send(());
    });
    Ok(ServerHandle {
        listen_addr,
        ws_url,
        pub_key,
        info,
        stop_request,
        shutdown_tx: Some(shutdown_tx),
        done_rx: Some(done_rx),
        discovery_path: Some(handle_discovery),
        pid,
    })
}

/// 若监听在通配地址（`0.0.0.0:port` / `[::]:port`），本机服务发现写入 `127.0.0.1:port` 兼容 Windows 与 macOS。
fn local_connect_addr(listen_addr: &str) -> String {
    match listen_addr.parse::<std::net::SocketAddr>() {
        Ok(sock) if sock.ip().is_unspecified() => format!("127.0.0.1:{}", sock.port()),
        _ => listen_addr.to_owned(),
    }
}

/// 监听 Hub 设置中的 `relay_url` 变更，按需启停或重建 WSS 中继监听。
async fn relay_supervisor(
    mut relay_rx: watch::Receiver<Option<String>>,
    node_id: String,
    keypair: NoiseKeypair,
    state: Arc<AppState>,
    mut stop_rx: watch::Receiver<bool>,
) {
    loop {
        if *stop_rx.borrow() {
            break;
        }
        let current_url = relay_rx.borrow_and_update().clone();
        let Some(url) = current_url else {
            tokio::select! {
                _ = stop_rx.changed() => break,
                res = relay_rx.changed() => if res.is_err() { break; },
            }
            continue;
        };

        let wss = WssTransport::for_hub(node_id.clone(), keypair.clone());
        let listener = match wss.listen(&url).await {
            Ok(l) => l,
            Err(err) => {
                tracing::warn!(error = %err, "启动 WSS 中继监听失败");
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    res = relay_rx.changed() => if res.is_err() { break; },
                }
                continue;
            }
        };

        loop {
            tokio::select! {
                _ = stop_rx.changed() => return,
                res = relay_rx.changed() => {
                    if res.is_err() {
                        return;
                    }
                    break;
                }
                accepted = listener.accept() => match accepted {
                    Ok(channel) => {
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            stream::handle_connection(channel, state).await;
                        });
                    }
                    Err(TransportError::Closed) => break,
                    Err(err) => {
                        tracing::warn!("WSS 中继接入暂遇错误: {err}");
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

async fn write_atomic(path: &Path, value: &serde_json::Value, pid: u32) -> Result<(), ServerError> {
    let bytes =
        serde_json::to_vec_pretty(value).map_err(|err| ServerError::Runtime(err.to_string()))?;
    let tmp = path.with_extension(format!("json.tmp.{pid}"));
    tokio::fs::write(&tmp, bytes)
        .await
        .map_err(|err| ServerError::Runtime(err.to_string()))?;
    tokio::fs::rename(&tmp, path)
        .await
        .map_err(|err| ServerError::Runtime(err.to_string()))
}

async fn accept_loop(
    listener: &dyn Listener,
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
