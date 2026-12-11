//! 客户端网络入口层：承接传输连接、鉴权配对、指令分发与实时事件推送。

pub mod auth;
mod auth_policy;
mod errors;
mod mcp;
pub(crate) mod quotas;
pub mod router;
pub(crate) mod settings;
pub mod stream;
mod stream_sync;
pub(crate) mod workspace;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mesh_protocol::{EventEnvelope, Reply, ServerInfo};
use mesh_providers::ProviderRegistry;
use mesh_transport::{
    LanTransport, Listener, NoiseKeypair, Transport, TransportError, WssTransport,
    detect_lan_addrs, lan_url,
};
use tokio::sync::{Mutex, Notify, Semaphore, broadcast, oneshot, watch};

use crate::gateway::auth::AuthService;
use crate::gateway::settings::SettingsService;
use crate::sessions::SessionManager;
use crate::storage::Store;
use crate::workspace::{
    BackgroundTaskManager, FileSystem, GitOps, TerminalManager, WebPreviewManager,
};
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

pub(crate) struct ServerMeta {
    pub node_id: String,
    pub version: String,
    pub platform: String,
    pub data_dir: String,
    pub log_path: String,
}

pub(crate) struct AppState {
    pub sessions: Arc<SessionManager>,
    pub fs: Arc<dyn FileSystem>,
    pub git: Arc<dyn GitOps>,
    pub terminals: TerminalManager,
    pub web_preview: WebPreviewManager,
    pub managed_browser_mcp: Arc<AtomicBool>,
    pub bg_tasks: Arc<BackgroundTaskManager>,
    pub ephemeral_tx: broadcast::Sender<EventEnvelope>,
    pub providers: Arc<ProviderRegistry>,
    pub auth: Arc<AuthService>,
    pub store: Arc<dyn Store>,
    pub settings: SettingsService,
    pub discovery: Discovery,
    pub meta: ServerMeta,
    pub listen_addr: String,
    /// 管理员 Link 发出「停止 Hub」时通知进程入口走优雅停机。
    pub stop_request: Arc<Notify>,
    /// 预握手读 Hello 并发上限（独立于未认证配对槽，防止配对占满锁死合法 Link 登录）。
    pub pre_hello_conns: Arc<Semaphore>,
    /// 未认证配对连接并发上限，防止未配对连接占满文件描述符。
    pub unauth_conns: Arc<Semaphore>,
    /// 服务停机广播信号，通知所有在途连接立刻结束并取消在途 RPC。
    pub shutdown_rx: watch::Receiver<bool>,
    /// 写指令幂等去重缓存。
    pub idempotency: IdempotencyCache,
}

impl AppState {
    /// 节点信息（名称始终取自 Hub 设置唯一真源）。
    pub async fn server_info(&self) -> ServerInfo {
        ServerInfo {
            node_id: self.meta.node_id.clone(),
            name: self.settings.get().await.name,
            version: self.meta.version.clone(),
            platform: self.meta.platform.clone(),
            data_dir: self.meta.data_dir.clone(),
            log_path: self.meta.log_path.clone(),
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
    write_lock: Mutex<()>,
    write_seq: AtomicU64,
}

impl Discovery {
    pub(crate) async fn write(&self, name: &str) -> Result<(), ServerError> {
        let _guard = self.write_lock.lock().await;
        let seq = self.write_seq.fetch_add(1, Ordering::Relaxed);
        let value = serde_json::json!({
            "ws_url": &self.ws_url,
            "listen_addr": &self.listen_addr,
            "node_id": &self.node_id,
            "node_name": name,
            "pub_key": &self.pub_key,
            "pid": self.pid,
        });
        write_atomic(&self.path, &value, self.pid, seq).await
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
#[allow(clippy::too_many_arguments)]
pub async fn serve(
    config: GatewayConfig,
    store: Arc<dyn Store>,
    fs: Arc<dyn FileSystem>,
    git: Arc<dyn GitOps>,
    providers: Arc<ProviderRegistry>,
    sessions: Arc<SessionManager>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
    web_preview: WebPreviewManager,
    managed_browser_mcp: Arc<AtomicBool>,
    bg_tasks: Arc<BackgroundTaskManager>,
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
    let meta = ServerMeta {
        node_id: auth.node_id().to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        platform: std::env::consts::OS.to_owned(),
        data_dir: data_dir.display().to_string(),
        log_path: data_dir.join("server.log").display().to_string(),
    };
    let info = ServerInfo {
        node_id: meta.node_id.clone(),
        name: current.name.clone(),
        version: meta.version.clone(),
        platform: meta.platform.clone(),
        data_dir: meta.data_dir.clone(),
        log_path: meta.log_path.clone(),
    };
    let now = chrono::Utc::now().timestamp_millis();
    let reset_ids = store
        .reset_busy_sessions(now)
        .await
        .map_err(|err| ServerError::Storage(err.to_string()))?;
    if !reset_ids.is_empty() {
        for sid in &reset_ids {
            let _ = store
                .append_event(
                    Some(sid),
                    mesh_protocol::Event::TurnFinished {
                        turn_id: format!("recovered-{now}"),
                        ok: false,
                        interrupted: true,
                        error: Some(mesh_protocol::ErrorPayload::new(
                            mesh_protocol::ErrorCode::AgentExited,
                            "Hub 重启，上轮运行已中断",
                        )),
                        duration_ms: 0,
                        wait_ms: 0,
                        model: None,
                        provider: None,
                        external_id: None,
                        usage: None,
                    },
                )
                .await;
        }
        tracing::info!(
            reset_count = reset_ids.len(),
            "已复位上次异常退出遗留的忙碌会话状态并闭合未结回合"
        );
    }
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
        write_lock: Mutex::new(()),
        write_seq: AtomicU64::new(0),
    };
    discovery.write(&current.name).await?;

    sessions.set_idle_minutes(current.idle_minutes);
    sessions
        .set_auto_compact(current.auto_compact.clone())
        .await;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();
    let (stop_tx, stop_rx) = watch::channel(false);
    let stop_request = Arc::new(Notify::new());
    let terminals = TerminalManager::new(ephemeral_tx.clone());
    let state = Arc::new(AppState {
        sessions,
        fs,
        git,
        terminals,
        web_preview,
        managed_browser_mcp,
        bg_tasks,
        ephemeral_tx,
        providers,
        auth: Arc::new(auth),
        store,
        settings,
        discovery,
        meta,
        listen_addr: listen_addr.clone(),
        stop_request: Arc::clone(&stop_request),
        pre_hello_conns: Arc::new(Semaphore::new(64)),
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
        // 先广播停机取消在途连接并封锁新子进程，再释放监听端口与全部会话，最后删 `server.json`。
        let _ = stop_tx.send(true);
        drop(listener);
        let _ = relay_task.await;
        state.terminals.shutdown_all();
        state.web_preview.shutdown_all().await;
        state.sessions.shutdown_all().await;
        drop(_discovery);
        let _ = done_tx.send(());
    });
    Ok(ServerHandle {
        listen_addr,
        ws_url,
        pub_key,
        info,
        stop_request,
        team_stop: None,
        bg_stop: None,
        web_proxy_stop: None,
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

/// 监听 Hub 设置中的 `relay_url` 变更，按需启停、指数退避重试或重建 WSS 中继监听。
async fn relay_supervisor(
    mut relay_rx: watch::Receiver<Option<String>>,
    node_id: String,
    keypair: NoiseKeypair,
    state: Arc<AppState>,
    mut stop_rx: watch::Receiver<bool>,
) {
    const MAX_BACKOFF_SECS: u64 = 30;
    let mut backoff_secs: u64 = 1;
    let mut last_url: Option<String> = None;
    loop {
        if *stop_rx.borrow() {
            break;
        }
        let current_url = relay_rx.borrow_and_update().clone();
        if current_url != last_url {
            last_url = current_url.clone();
            backoff_secs = 1;
        }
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
                tracing::warn!(
                    error = %err,
                    retry_secs = backoff_secs,
                    "启动 WSS 中继监听失败，稍后指数退避重试"
                );
                let delay = Duration::from_secs(backoff_secs);
                backoff_secs = (backoff_secs * 2).min(MAX_BACKOFF_SECS);
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    res = relay_rx.changed() => if res.is_err() { break; },
                    _ = tokio::time::sleep(delay) => {}
                }
                continue;
            }
        };

        let mut closed_unexpectedly = false;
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
                        backoff_secs = 1;
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            stream::handle_connection(channel, state).await;
                        });
                    }
                    Err(TransportError::Closed) => {
                        closed_unexpectedly = true;
                        break;
                    }
                    Err(err) => {
                        tracing::warn!("WSS 中继接入暂遇错误: {err}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
        if closed_unexpectedly {
            let delay = Duration::from_secs(backoff_secs);
            backoff_secs = (backoff_secs * 2).min(MAX_BACKOFF_SECS);
            tracing::warn!(
                retry_secs = delay.as_secs(),
                "WSS 中继监听通道已关闭，稍后重建"
            );
            tokio::select! {
                _ = stop_rx.changed() => break,
                res = relay_rx.changed() => if res.is_err() { break; },
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }
}

async fn write_atomic(
    path: &Path,
    value: &serde_json::Value,
    pid: u32,
    seq: u64,
) -> Result<(), ServerError> {
    let bytes =
        serde_json::to_vec_pretty(value).map_err(|err| ServerError::Runtime(err.to_string()))?;
    let tmp = path.with_extension(format!("json.tmp.{pid}.{seq}"));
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
