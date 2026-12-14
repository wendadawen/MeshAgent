//! 客户端网络入口层：承接传输连接、鉴权配对、指令分发与实时事件推送。

pub mod auth;
mod errors;
mod idempotency;
mod mcp;
pub mod router;
pub(crate) mod settings;
pub mod stream;
mod stream_sync;
pub(crate) mod workspace;

use self::idempotency::IdempotencyCache;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{EventEnvelope, ServerInfo};
use mesh_providers::ProviderRegistry;
use mesh_transport::{
    LanListener, Listener, NoiseKeypair, TransportError, WssListener, detect_lan_addrs, lan_url,
};
use tokio::sync::{Mutex, Notify, Semaphore, broadcast, oneshot, watch};

use crate::gateway::auth::AuthService;
use crate::gateway::settings::SettingsService;
use crate::sessions::SessionManager;
use crate::storage::Store;
use crate::workspace::{BackgroundTaskManager, BgMcpServer, FileSystem, GitOps, WebPreviewManager};
use crate::{ServerError, ServerHandle};

/// 网关启动配置。
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub bind_addr: String,
    pub data_dir: PathBuf,
    pub node_name: String,
}

/// 网关运行期共享依赖（由装配入口一次性注入，收口多裸参并统一停机广播与清理钩子）。
pub struct GatewayDeps {
    pub store: Arc<dyn Store>,
    pub fs: Arc<dyn FileSystem>,
    pub git: Arc<dyn GitOps>,
    pub providers: Arc<ProviderRegistry>,
    pub sessions: Arc<SessionManager>,
    pub ephemeral_tx: broadcast::Sender<EventEnvelope>,
    pub web_preview: WebPreviewManager,
    pub bg_tasks: Arc<BackgroundTaskManager>,
    pub bg_mcp: Arc<BgMcpServer>,
    /// 停机时需一并广播关闭的后台组件通知句柄（总控、后台任务、CDP 代理等）。
    pub shutdown_notifiers: Vec<Arc<Notify>>,
    /// 停机时需同步执行的本地清理钩子（如回收 `team-*.token` 与 `bg-tokens` 凭据）。
    pub on_shutdown: Vec<Box<dyn FnOnce() + Send>>,
}

pub(crate) struct ServerMeta {
    pub node_id: String,
    pub version: String,
    pub platform: String,
    pub data_dir: String,
    pub log_path: String,
}

/// 跟踪脱离连接取消边界的后台写任务，确保停机时有界等待落盘与服务发现清理收敛。
#[derive(Default)]
pub(crate) struct DetachedTasks {
    count: std::sync::atomic::AtomicUsize,
    idle: Notify,
}

pub(crate) struct DetachedPermit(Arc<DetachedTasks>);

impl Drop for DetachedPermit {
    fn drop(&mut self) {
        if self
            .0
            .count
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst)
            == 1
        {
            self.0.idle.notify_waiters();
        }
    }
}

impl DetachedTasks {
    pub(crate) fn track(self: &Arc<Self>) -> DetachedPermit {
        self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        DetachedPermit(Arc::clone(self))
    }

    pub(crate) async fn wait_empty(&self) {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.count.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }
}

pub(crate) struct AppState {
    pub sessions: Arc<SessionManager>,
    pub fs: Arc<dyn FileSystem>,
    pub git: Arc<dyn GitOps>,
    pub web_preview: WebPreviewManager,
    pub bg_tasks: Arc<BackgroundTaskManager>,
    pub bg_mcp: Arc<BgMcpServer>,
    pub ephemeral_tx: broadcast::Sender<EventEnvelope>,
    pub providers: Arc<ProviderRegistry>,
    pub auth: Arc<AuthService>,
    pub store: Arc<dyn Store>,
    pub settings: SettingsService,
    pub discovery: Discovery,
    pub meta: ServerMeta,
    pub listen_addr: String,
    /// 已配对 Link 发出「停止 Hub」时通知进程入口走优雅停机。
    pub stop_request: Arc<Notify>,
    /// 预握手读 Hello 并发上限（独立于未认证配对槽，防止配对占满锁死合法 Link 登录）。
    pub pre_hello_conns: Arc<Semaphore>,
    /// 未认证配对连接并发上限，防止未配对连接占满文件描述符。
    pub unauth_conns: Arc<Semaphore>,
    /// 服务停机广播信号，通知所有在途连接立刻结束并取消在途 RPC。
    pub shutdown_rx: watch::Receiver<bool>,
    /// 写指令幂等去重缓存。
    pub idempotency: Arc<IdempotencyCache>,
    /// 脱钩写任务计数器，停机时有界等待收敛。
    pub detached_tasks: Arc<DetachedTasks>,
}

impl AppState {
    /// 已授权的停机请求不随对端断开取消；写出响应或达到上限后通知进程退出。
    async fn stop_after_reply(&self, send: impl Future<Output = bool>) -> bool {
        let sent = tokio::time::timeout(Duration::from_secs(2), send)
            .await
            .unwrap_or(false);
        self.stop_request.notify_one();
        sent
    }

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
}

impl Discovery {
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
            crate::storage::secrets::write_private_atomic(&path, &bytes)
        })
        .await
        .map_err(|err| ServerError::Runtime(err.to_string()))?
        .map_err(|err| ServerError::Runtime(err.to_string()))
    }
}

struct DiscoveryFile {
    path: PathBuf,
    pid: u32,
    done: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for DiscoveryFile {
    fn drop(&mut self) {
        if !self.done.swap(true, std::sync::atomic::Ordering::SeqCst) {
            remove_discovery_if_owned(&self.path, self.pid);
        }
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

/// 唤醒已逾期定时器之前，先复位遗留忙碌状态并装配用户设置，避免误排队或重置刚开始的系统回合。
pub(crate) async fn prepare_sessions(
    store: Arc<dyn Store>,
    sessions: &SessionManager,
    node_name: String,
) -> Result<SettingsService, ServerError> {
    let now = chrono::Utc::now().timestamp_millis();
    let reset_ids = store
        .reset_busy_sessions(now)
        .await
        .map_err(|err| ServerError::Storage(err.to_string()))?;
    if !reset_ids.is_empty() {
        tracing::info!(
            reset_count = reset_ids.len(),
            "已复位上次异常退出遗留的忙碌会话状态并闭合未结回合"
        );
    }
    let settings = SettingsService::load(Arc::clone(&store), node_name)
        .await
        .map_err(|err| ServerError::Storage(err.to_string()))?;
    settings::sync_sessions(sessions, &settings.get().await).await;
    Ok(settings)
}

/// 绑定监听、原子写入服务发现文件，并在后台同时接受局域网与动态 WSS 中继连接。
pub async fn serve(config: GatewayConfig, deps: GatewayDeps) -> Result<ServerHandle, ServerError> {
    let GatewayConfig {
        bind_addr,
        data_dir,
        node_name,
    } = config;
    let GatewayDeps {
        store,
        fs,
        git,
        providers,
        sessions,
        ephemeral_tx,
        web_preview,
        bg_tasks,
        bg_mcp,
        shutdown_notifiers,
        on_shutdown,
    } = deps;
    let auth = AuthService::open(Arc::clone(&store), &data_dir).await?;
    let keypair = auth.keypair().clone();
    let pub_key = auth.pub_key_base64();
    // 必须先绑定监听端口成功再复位忙碌会话与恢复后台任务，避免端口冲突时干扰另一个在运 Hub，
    // 同时在开放连接接入前完成恢复，避免新请求覆盖尚未加载的旧任务快照。
    let listener = LanListener::bind(&bind_addr, Arc::new(keypair.clone()))
        .await
        .map_err(|err| ServerError::Transport(err.to_string()))?;
    let settings = prepare_sessions(Arc::clone(&store), &sessions, node_name).await?;
    let active_sessions: Vec<String> = store
        .list_sessions(false, None)
        .await
        .map_err(|err| ServerError::Storage(err.to_string()))?
        .into_iter()
        .map(|s| s.id)
        .collect();
    bg_tasks.restore(&active_sessions).await;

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
    };
    discovery.write(&current.name).await?;

    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();
    let (stop_tx, stop_rx) = watch::channel(false);
    let stop_request = Arc::new(Notify::new());
    let bg_shutdown = Arc::clone(&bg_tasks);
    let state = Arc::new(AppState {
        sessions,
        fs,
        git,
        web_preview,
        bg_tasks,
        bg_mcp,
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
        idempotency: Arc::new(IdempotencyCache::new()),
        detached_tasks: Arc::new(DetachedTasks::default()),
    });
    let handle_discovery = discovery_path.clone();
    let discovery_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let task_discovery_done = Arc::clone(&discovery_done);
    let relay_node_id = info.node_id.clone();
    tokio::spawn(async move {
        let _discovery = DiscoveryFile {
            path: discovery_path,
            pid,
            done: task_discovery_done,
        };
        let relay_task = tokio::spawn(relay_supervisor(
            relay_rx,
            relay_node_id,
            keypair,
            Arc::clone(&state),
            stop_rx,
        ));
        accept_loop(&listener, shutdown_rx, Arc::clone(&state)).await;
        // 先广播停机取消在途连接并封锁新子进程，释放监听端口并有界等待已脱钩写任务，再并发回收各组件，最后删 `server.json`。
        let _ = stop_tx.send(true);
        drop(listener);
        let _ =
            tokio::time::timeout(Duration::from_secs(3), state.detached_tasks.wait_empty()).await;
        tokio::join!(
            async {
                let _ = relay_task.await;
            },
            state.bg_tasks.shutdown(),
            state.web_preview.shutdown_all(),
            state.sessions.shutdown_all(),
        );
        drop(_discovery);
        let _ = done_tx.send(());
    });
    Ok(ServerHandle {
        bg_shutdown,
        listen_addr,
        ws_url,
        pub_key,
        info,
        stop_request,
        shutdown_notifiers,
        on_shutdown,
        shutdown_tx: Some(shutdown_tx),
        done_rx: Some(done_rx),
        discovery_path: Some(handle_discovery),
        discovery_done,
        pid,
        data_lock: None,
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

        let listener = match WssListener::connect(&url, node_id.clone(), Arc::new(keypair.clone()))
        {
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
                open = accept_next(&listener, &state) => {
                    if !open {
                        closed_unexpectedly = true;
                        break;
                    }
                    backoff_secs = 1;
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

async fn accept_loop(
    listener: &dyn Listener,
    shutdown: oneshot::Receiver<()>,
    state: Arc<AppState>,
) {
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = shutdown.as_mut() => break,
            open = accept_next(listener, &state) => if !open { break; },
        }
    }
}

/// 两种监听共用接入与退避逻辑；停机或切换中继可随时取消正在等待的重试。
async fn accept_next(listener: &dyn Listener, state: &Arc<AppState>) -> bool {
    let mut delay = Duration::from_millis(50);
    loop {
        match listener.accept().await {
            Ok(channel) => {
                tokio::spawn(stream::handle_connection(channel, Arc::clone(state)));
                return true;
            }
            Err(TransportError::Closed) => return false,
            Err(err) => {
                tracing::warn!("接入暂遇错误，稍后重试: {err}");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(1));
            }
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[tokio::test]
async fn stop_notification_waits_for_reply_completion() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = tests::test_app_state().await?;
    let (release, blocked) = oneshot::channel();
    let send = state.stop_after_reply(async { blocked.await.is_ok() });
    let check = async {
        // 首次轮询写操作后，通知不得早于写完成信号。
        tokio::select! {
            biased;
            _ = state.stop_request.notified() => return false,
            _ = std::future::ready(()) => {}
        }
        let _ = release.send(());
        state.stop_request.notified().await;
        true
    };
    let (sent, ordered) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(biased; send, check)
    })
    .await?;
    assert!(sent && ordered);
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn discovery_write_persists_valid_private_json_atomically()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("mesh-discovery-{}", uuid::Uuid::new_v4()));
    let path = dir.join("server.json");
    let discovery = Discovery {
        path: path.clone(),
        ws_url: "ws://127.0.0.1:39771".into(),
        listen_addr: "127.0.0.1:39771".into(),
        node_id: "node-1".into(),
        pub_key: "pub-1".into(),
        pid: std::process::id(),
        write_lock: Mutex::new(()),
    };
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
