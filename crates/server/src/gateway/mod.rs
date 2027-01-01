//! 客户端网络入口层：承接传输连接、鉴权配对、指令分发与实时事件推送。

mod activity;
pub mod auth;
mod discovery;
mod errors;
mod focus;
mod idempotency;
#[cfg(unix)]
mod idle_stop;
mod mcp;
mod router;
mod settings;
mod storage_hygiene;
mod stream;
mod stream_budget;
mod stream_handshake;
mod stream_sync;
mod supervisor;
pub(crate) mod workspace;

#[cfg(test)]
pub(crate) use self::discovery::remove_discovery_if_owned;
pub(crate) use self::discovery::{Discovery, DiscoveryFile, DiscoveryMeta};
use self::idempotency::new_gateway_idempotency_cache;
use self::supervisor::{accept_loop, local_connect_addr, relay_supervisor, spawn_network_watcher};
use crate::idempotency::IdempotencyCache;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{EventEnvelope, ServerInfo};
use mesh_providers::ProviderRegistry;
use mesh_transport::{
    LanDiscoveryResponder, LanListener, Listener, detect_lan_addrs, filter_remote_lan_addrs,
    lan_url,
};
use tokio::sync::{Notify, Semaphore, broadcast, oneshot, watch};

use crate::gateway::auth::AuthService;
use crate::gateway::settings::SettingsService;
use crate::sessions::SessionManager;
use crate::storage::SqliteStore;
use crate::workspace::{
    BackgroundTaskManager, BgMcpServer, LocalFileSystem, LocalGitOps, WebCdpProxy,
    WebPreviewManager,
};
use crate::{ServerError, ServerHandle};

/// 停机与启动回滚阶段等待脱钩后台任务收敛上限（严格收敛于外层 30s 预算内）。
pub(crate) const DETACHED_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
/// 停机阶段等待中继与活跃快照协作任务退出的上限。
const COMPONENT_TASK_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// 按本进程 PID 归属兜底清理 `server.json` 与 `runtime/activity.json`。
pub(crate) fn remove_owned_runtime_files(data_dir: &std::path::Path, pid: u32) {
    discovery::remove_discovery_if_owned(&data_dir.join("server.json"), pid);
    discovery::remove_discovery_if_owned(&data_dir.join(activity::ACTIVITY_REL_PATH), pid);
}

/// 网关启动配置。
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub bind_addr: String,
    pub data_dir: PathBuf,
    pub node_name: String,
}

/// 取消归档成功恢复活跃态时的同步外部回调（解耦 `gateway` 与 `team`）。
pub type SessionUnarchivedHook = Arc<dyn Fn(&str) + Send + Sync>;

/// 网关运行期共享依赖（由装配入口一次性注入，收口多裸参并统一停机广播与清理钩子）。
pub struct GatewayDeps {
    pub store: Arc<SqliteStore>,
    pub fs: Arc<LocalFileSystem>,
    pub git: Arc<LocalGitOps>,
    pub providers: Arc<ProviderRegistry>,
    pub sessions: Arc<SessionManager>,
    pub ephemeral_tx: broadcast::Sender<EventEnvelope>,
    pub web_preview: WebPreviewManager,
    pub web_proxy: Option<Arc<WebCdpProxy>>,
    pub bg_tasks: Arc<BackgroundTaskManager>,
    pub bg_mcp: Arc<BgMcpServer>,
    /// 与 `StartupRollback` 共享的脱钩任务计数器，确保启动期取消回滚也会等在途写盘收敛。
    pub(crate) detached_tasks: Arc<DetachedTasks>,
    /// 与 `StartupRollback` 共享的取消标志，用于在 `spawn_blocking` 写盘/清扫间隙尽早中止。
    pub(crate) cancel_flag: Arc<std::sync::atomic::AtomicBool>,
    /// 取消归档成功恢复活跃态时同步触发的外部回调（如解除 `team` 父会话令牌封闭集，不反向依赖 `team`）。
    pub on_session_unarchived: Option<SessionUnarchivedHook>,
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

/// 宿主机实时非回环局域网地址快照（单调版本号），供握手与心跳增量同步最新局域网 IP。
#[derive(Default)]
pub(in crate::gateway) struct LanAddrsSnapshot(std::sync::Mutex<(u64, Vec<String>)>);

impl LanAddrsSnapshot {
    pub(in crate::gateway) fn new(addrs: Vec<String>) -> Self {
        let rev = u64::from(!addrs.is_empty());
        Self(std::sync::Mutex::new((rev, addrs)))
    }

    pub(in crate::gateway) fn update(&self, addrs: Vec<String>) -> u64 {
        let mut guard = crate::util::lock_unpoisoned(&self.0);
        guard.0 = guard.0.saturating_add(1).max(1);
        guard.1 = addrs;
        guard.0
    }

    pub(in crate::gateway) fn current(&self) -> (u64, Vec<String>) {
        crate::util::lock_unpoisoned(&self.0).clone()
    }

    /// 当宿主机局域网地址版本前进且非空时，推进连接已同步版本并返回最新列表；否则零开销返回空。
    pub(in crate::gateway) fn take_if_changed(&self, seen_rev: &mut u64) -> Vec<String> {
        let guard = crate::util::lock_unpoisoned(&self.0);
        if guard.0 <= *seen_rev || guard.1.is_empty() {
            return Vec::new();
        }
        *seen_rev = guard.0;
        guard.1.clone()
    }
}

pub(crate) struct AppState {
    pub sessions: Arc<SessionManager>,
    pub fs: Arc<LocalFileSystem>,
    pub git: Arc<LocalGitOps>,
    pub web_preview: WebPreviewManager,
    pub web_proxy: Option<Arc<WebCdpProxy>>,
    pub bg_tasks: Arc<BackgroundTaskManager>,
    pub bg_mcp: Arc<BgMcpServer>,
    pub ephemeral_tx: broadcast::Sender<EventEnvelope>,
    pub providers: Arc<ProviderRegistry>,
    pub auth: Arc<AuthService>,
    pub store: Arc<SqliteStore>,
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
    pub idempotency: Arc<IdempotencyCache<String, mesh_protocol::Reply>>,
    /// 脱钩写任务计数器，停机时有界等待收敛。
    pub detached_tasks: Arc<DetachedTasks>,
    /// 按会话粒度串行化归档/解档与其资源清理/重开。
    pub archive_locks: crate::util::KeyedLocks,
    /// 在线连接聚焦会话与桌面端存在感注册表。
    pub focus: focus::FocusRegistry,
    /// 当前持有桌面端内置浏览器注册的连接与其 `link_id`（用于瞬态重连宽限注销）。
    pub desktop_browser_conn: std::sync::Mutex<Option<(uuid::Uuid, String)>>,
    /// 缓存最新可见水位 `(top_visible_seq, budget, result)`，避免每次建连重复水合 16 MiB 图片。
    pub(in crate::gateway) visible_latest_cache:
        tokio::sync::Mutex<Option<(u64, usize, stream_sync::VisibleLatest)>>,
    /// 宿主机实时非回环局域网地址快照（由网卡监测器更新，供握手与心跳增量推送）。
    pub(in crate::gateway) lan_addrs: LanAddrsSnapshot,
    /// 取消归档后同步通知外部协调器恢复会话令牌签发资格。
    pub(in crate::gateway) on_session_unarchived: Option<SessionUnarchivedHook>,
}

impl AppState {
    /// 仅在停机响应确认写出后通知进程退出；写出失败、超时或连接取消时不触发停机。
    async fn stop_after_reply(&self, send: impl Future<Output = bool>) -> bool {
        let sent = tokio::time::timeout(Duration::from_secs(2), send)
            .await
            .unwrap_or(false);
        if sent {
            self.stop_request.notify_one();
        }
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

    /// 返回当前可用于远端设备直连的非回环局域网地址列表（`host:port`）及版本号。
    pub fn remote_lan_addrs_snapshot(&self) -> (u64, Vec<String>) {
        let (rev, addrs) = self.lan_addrs.current();
        if rev > 0 && !addrs.is_empty() {
            (rev, addrs)
        } else {
            (0, filter_remote_lan_addrs(self.lan_addrs()))
        }
    }
}

/// 唤醒已逾期定时器之前，先复位遗留忙碌状态并装配用户设置，避免误排队或重置刚开始的系统回合。
pub(crate) async fn prepare_sessions(
    store: Arc<SqliteStore>,
    sessions: &SessionManager,
    node_name: String,
) -> Result<SettingsService, ServerError> {
    let now = crate::util::now_ms();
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
        web_proxy,
        bg_tasks,
        bg_mcp,
        detached_tasks,
        cancel_flag,
        on_session_unarchived,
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
        version: crate::server_version(),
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
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();
    let (stop_tx, stop_rx) = watch::channel(false);
    let pid = std::process::id();
    let discovery_path = data_dir.join("server.json");
    let discovery_guard = DiscoveryFile {
        path: discovery_path.clone(),
        pid,
        done: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let activity_path = data_dir.join(activity::ACTIVITY_REL_PATH);
    let activity_guard = activity::ActivityFile {
        path: activity_path.clone(),
        pid,
        done: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let discovery = Discovery::new(DiscoveryMeta {
        path: discovery_path,
        ws_url: ws_url.clone(),
        listen_addr: listen_addr.clone(),
        node_id: info.node_id.clone(),
        pub_key: pub_key.clone(),
        pid,
        version: info.version.clone(),
        embedded: discovery::is_embedded_hub(),
    });
    #[cfg(unix)]
    let switch_listener = idle_stop::bind(&data_dir);
    discovery
        .write(&current.name, &detached_tasks, &stop_rx, Some(&cancel_flag))
        .await?;

    let stop_request = Arc::new(Notify::new());
    let bg_shutdown = Arc::clone(&bg_tasks);
    let state = Arc::new(AppState {
        sessions,
        fs,
        git,
        web_preview,
        web_proxy,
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
        idempotency: Arc::new(new_gateway_idempotency_cache()),
        detached_tasks,
        archive_locks: crate::util::KeyedLocks::default(),
        focus: focus::FocusRegistry::default(),
        desktop_browser_conn: std::sync::Mutex::new(None),
        visible_latest_cache: tokio::sync::Mutex::new(None),
        lan_addrs: LanAddrsSnapshot::new(filter_remote_lan_addrs(lan_addrs)),
        on_session_unarchived,
    });
    #[cfg(unix)]
    idle_stop::listen(&data_dir, &state, switch_listener);
    let mut activity_task = activity::spawn_activity_tracker(
        activity::ActivityTarget {
            path: activity_path,
            pid,
            detached: Some(Arc::clone(&state.detached_tasks)),
            cancel_flag: Some(Arc::clone(&cancel_flag)),
        },
        Arc::clone(&state.sessions),
        Arc::clone(&state.bg_tasks),
        state.ephemeral_tx.clone(),
        stop_rx.clone(),
    )
    .await;
    // 启动期陈旧产物清扫置于 `spawn_activity_tracker` 之后并纳入 `detached_tasks` 跟踪与取消协作。
    let sweep_dir = data_dir.clone();
    let sweep_permit = state.detached_tasks.track();
    let sweep_stop = stop_rx.clone();
    let sweep_cancel = Arc::clone(&cancel_flag);
    drop(tokio::task::spawn_blocking(move || {
        let _permit = sweep_permit;
        storage_hygiene::startup_sweep_cancellable(&sweep_dir, &|| {
            *sweep_stop.borrow() || sweep_cancel.load(std::sync::atomic::Ordering::Acquire)
        });
    }));
    let relay_node_id = info.node_id.clone();
    let discover_node_id = info.node_id.clone();
    let discover_listen_addr = listen_addr.clone();
    let net_listen_addr = listen_addr.clone();
    tokio::spawn(async move {
        let _discovery = discovery_guard;
        let _activity = activity_guard;
        let mut udp_discovery_task =
            LanDiscoveryResponder::spawn(discover_node_id, discover_listen_addr, stop_rx.clone());
        let (mut net_watcher_task, net_wake_rx) =
            spawn_network_watcher(net_listen_addr, Arc::clone(&state), stop_rx.clone());
        let mut relay_task = tokio::spawn(relay_supervisor(
            relay_rx,
            relay_node_id,
            keypair,
            Arc::clone(&state),
            net_wake_rx,
            stop_rx,
        ));
        accept_loop(&listener, shutdown_rx, Arc::clone(&state)).await;
        // 停机严格顺序：广播取消 -> 并发收束 relay/net/discovery/activity/bg_tasks/web_preview/sessions
        // -> 等全部 detached_tasks 写盘收敛 -> 最后删本 PID `activity.json` 与 `server.json`。
        cancel_flag.store(true, std::sync::atomic::Ordering::Release);
        let _ = stop_tx.send(true);
        drop(listener);
        tokio::join!(
            async {
                if tokio::time::timeout(COMPONENT_TASK_WAIT_TIMEOUT, &mut relay_task)
                    .await
                    .is_err()
                {
                    relay_task.abort();
                }
            },
            async {
                if tokio::time::timeout(COMPONENT_TASK_WAIT_TIMEOUT, &mut net_watcher_task)
                    .await
                    .is_err()
                {
                    net_watcher_task.abort();
                }
            },
            async {
                if let Some(ref mut task) = udp_discovery_task
                    && tokio::time::timeout(COMPONENT_TASK_WAIT_TIMEOUT, &mut *task)
                        .await
                        .is_err()
                {
                    task.abort();
                }
            },
            async {
                if tokio::time::timeout(COMPONENT_TASK_WAIT_TIMEOUT, &mut activity_task)
                    .await
                    .is_err()
                {
                    activity_task.abort();
                }
            },
            state.bg_tasks.shutdown(),
            state.web_preview.shutdown(),
            state.sessions.shutdown_all(),
        );
        let _ =
            tokio::time::timeout(DETACHED_WAIT_TIMEOUT, state.detached_tasks.wait_empty()).await;
        drop(_activity);
        drop(_discovery);
        drop(state);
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
    })
}

#[cfg(test)]
mod critical_fixes_tests;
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
