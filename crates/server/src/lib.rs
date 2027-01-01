//! MeshAgent 电脑端后台主服务（Mac / Windows / Linux 通用）。
//!
//! 内部严格三层单向无环：
//! - 底座：`storage`、`workspace`（互不依赖）；
//! - 核心：`sessions`（仅依赖 `storage` 与 `providers` 抽象接口）；
//! - 上层：`gateway` 与 `team`（互不调用，仅向下组装）。

pub mod fs_util;
pub mod gateway;
pub(crate) mod idempotency;
pub mod logging;
pub mod sessions;
pub mod storage;
pub mod team;
pub mod util;
pub mod workspace;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mesh_protocol::ServerInfo;
use mesh_providers::{AgyDriver, ClaudeDriver, CodexDriver, MockDriver, ProviderRegistry};
use thiserror::Error;
use tokio::sync::{Notify, oneshot};

use crate::fs_util::{DataDirLock, acquire_data_dir_lock};
use crate::gateway::{GatewayConfig, GatewayDeps};
use crate::sessions::{SessionError, SessionManager};
use crate::storage::SqliteStore;
use crate::team::TeamCoordinator;
use crate::workspace::{
    BackgroundTaskManager, BgMcpServer, LocalFileSystem, LocalGitOps, WebCdpProxy,
    WebPreviewManager, is_safe_bg_tool,
};

/// 优雅停机外层等待预算：严格大于最坏串行阶段累加（`max(relay 2s, activity 2s, 组件 ~8s) + detached_tasks 10s + store.close`）。
const SHUTDOWN_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// 服务端启动与运行错误。
#[derive(Debug, Error)]
pub enum ServerError {
    #[error("存储初始化失败: {0}")]
    Storage(String),
    #[error("传输层监听失败: {0}")]
    Transport(String),
    #[error("服务运行异常: {0}")]
    Runtime(String),
}

/// 启动时确定可用驱动；纯模拟测试不得触发本机 CLI 探测。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverSet {
    Native,
    NativeAndMock,
    MockOnly,
}

/// 启动后台服务的配置参数。
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// 监听地址（默认 `0.0.0.0:39771`，测试可传 `127.0.0.1:0` 自动分配端口）。
    pub bind_addr: String,
    /// 本地数据目录（存放 SQLite 数据库、日志、服务发现与首次配对码文件）。
    pub data_dir: PathBuf,
    /// Hub 默认名称（未在 Hub 设置里改过名时使用，默认取电脑名）。
    pub node_name: String,
    pub drivers: DriverSet,
}

/// 已启动的后台服务句柄（支持获取真实监听地址、等待停止请求与优雅关闭）。
pub struct ServerHandle {
    pub listen_addr: String,
    pub ws_url: String,
    pub pub_key: String,
    pub info: ServerInfo,
    bg_shutdown: Arc<BackgroundTaskManager>,
    stop_request: Arc<Notify>,
    shutdown_notifiers: Vec<Arc<Notify>>,
    on_shutdown: Vec<Box<dyn FnOnce() + Send>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    done_rx: Option<oneshot::Receiver<()>>,
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.begin_shutdown();
    }
}

impl ServerHandle {
    /// 获取当前 Hub 正在运行的后台任务管理器引用（供真实链路集成测试核验任务闸门状态）。
    pub fn bg_tasks(&self) -> &Arc<BackgroundTaskManager> {
        &self.bg_shutdown
    }

    /// 等待任意已配对 Link 发出「停止 Hub」请求。
    pub async fn stop_requested(&self) {
        self.stop_request.notified().await;
    }

    fn begin_shutdown(&mut self) {
        self.bg_shutdown.begin_shutdown();
        for stop in self.shutdown_notifiers.drain(..) {
            stop.notify_waiters();
        }
        for hook in self.on_shutdown.drain(..) {
            hook();
        }
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }

    /// 同步触发后台服务停止与任务快照落盘；异步资源回收、`server.json`/`activity.json` 清理与数据目录独占锁释放
    /// 由后台停机链路接管（需等待停机彻底收敛后再复用数据目录时请调用 [`Self::shutdown_async`]）。
    pub fn shutdown(mut self) {
        self.begin_shutdown();
        self.bg_shutdown.drain_snapshot_writes();
    }

    /// 异步等待监听关闭、全部组件并发优雅回收、搜索索引落库与数据目录独占锁释放（最多 30 秒）。
    /// 超时后绝不在 `DataDirLock` 释放前单方面提前删 `server.json`，由后台停机任务收尾统一清理。
    pub async fn shutdown_async(mut self) {
        self.begin_shutdown();
        if let Some(done) = self.done_rx.take()
            && tokio::time::timeout(SHUTDOWN_WAIT_TIMEOUT, done)
                .await
                .is_err()
        {
            self.bg_shutdown.drain_snapshot_writes();
            tracing::warn!(
                "优雅停机等待超时，保留 server.json 与 activity.json 直至后台停机收尾并释放 hub.lock"
            );
        }
    }
}

/// 启动阶段统一回滚与 RAII 兜底守卫：确保 `attach_log_file` 后任意失败或取消分支，
/// 必先关闭搜索索引并摘除当前目录的日志文件句柄，最后才释放数据目录独占锁。
struct StartupRollback {
    armed: bool,
    pid: u32,
    data_dir: PathBuf,
    data_lock: Option<DataDirLock>,
    detached_tasks: Arc<gateway::DetachedTasks>,
    cancel_flag: Arc<std::sync::atomic::AtomicBool>,
    store: Option<Arc<SqliteStore>>,
    sessions: Option<Arc<SessionManager>>,
    team: Option<Arc<TeamCoordinator>>,
    bg_tasks: Option<Arc<BackgroundTaskManager>>,
    bg_mcp: Option<Arc<BgMcpServer>>,
    web_preview: Option<WebPreviewManager>,
    web_proxy: Option<Arc<WebCdpProxy>>,
}

impl StartupRollback {
    fn new(data_dir: PathBuf, data_lock: DataDirLock) -> Self {
        Self {
            armed: true,
            pid: std::process::id(),
            data_dir,
            data_lock: Some(data_lock),
            detached_tasks: Arc::new(gateway::DetachedTasks::default()),
            cancel_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            store: None,
            sessions: None,
            team: None,
            bg_tasks: None,
            bg_mcp: None,
            web_preview: None,
            web_proxy: None,
        }
    }

    fn disarm_into_lock(&mut self) -> Option<(PathBuf, DataDirLock)> {
        self.armed = false;
        let lock = self.data_lock.take()?;
        Some((std::mem::take(&mut self.data_dir), lock))
    }

    async fn rollback(mut self) {
        self.cancel_flag
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(team) = &self.team {
            team.begin_shutdown();
        }
        if let Some(bg) = &self.bg_tasks {
            bg.begin_shutdown();
        }
        if let Some(proxy) = &self.web_proxy {
            proxy.shutdown_handle().notify_waiters();
        }
        let bg = self.bg_tasks.take();
        let preview = self.web_preview.take();
        let sessions = self.sessions.take();
        tokio::join!(
            async {
                if let Some(bg) = bg {
                    bg.shutdown().await;
                }
            },
            async {
                if let Some(preview) = preview {
                    preview.shutdown().await;
                }
            },
            async {
                if let Some(sessions) = sessions {
                    sessions.shutdown_all().await;
                }
            },
        );
        if let Some(team) = self.team.take() {
            team.cleanup_all_tokens();
        }
        if let Some(bg_mcp) = self.bg_mcp.take() {
            bg_mcp.cleanup_all_tokens();
        }
        if let Some(proxy) = self.web_proxy.take() {
            proxy.cleanup_all_tokens();
        }
        // 等在途 `discovery.write` / 初始 `write_activity` / `startup_sweep` 收敛后再删死 PID 文件与释放 `hub.lock`。
        let _ = tokio::time::timeout(
            gateway::DETACHED_WAIT_TIMEOUT,
            self.detached_tasks.wait_empty(),
        )
        .await;
        gateway::remove_owned_runtime_files(&self.data_dir, self.pid);
        if let Some(store) = self.store.take() {
            store.close().await;
            drop(store);
        }
        if let Some(lock) = self.data_lock.take() {
            logging::detach_log_file(&self.data_dir);
            self.armed = false;
            drop(lock);
        } else {
            self.armed = false;
        }
    }
}

impl Drop for StartupRollback {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.cancel_flag
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(team) = self.team.take() {
            team.begin_shutdown();
        }
        if let Some(bg_mcp) = self.bg_mcp.take() {
            bg_mcp.cleanup_all_tokens();
        }
        if let Some(proxy) = self.web_proxy.take() {
            proxy.shutdown_handle().notify_waiters();
            proxy.cleanup_all_tokens();
        }
        if let Some(bg) = self.bg_tasks.take() {
            bg.begin_shutdown();
        }
        gateway::remove_owned_runtime_files(&self.data_dir, self.pid);
        drop(self.web_preview.take());
        drop(self.sessions.take());
        drop(self.store.take());
        if let Some(lock) = self.data_lock.take() {
            logging::detach_log_file(&self.data_dir);
            drop(lock);
        }
    }
}

/// 唯一装配入口：先抢占数据目录独占锁并挂载文件日志，再组装存储、工作区、厂商驱动、会话引擎与网关并开始监听。
pub async fn start_server(config: ServerConfig) -> Result<ServerHandle, ServerError> {
    match start_server_with_cancel(config, None).await? {
        Some(handle) => Ok(handle),
        None => Err(ServerError::Runtime("启动期间收到退出信号".into())),
    }
}

/// 支持取消信号的装配入口：启动期间收到退出信号时先丢弃未完成启动 future，再完整执行异步 `StartupRollback::rollback().await`。
pub async fn start_server_with_cancel(
    config: ServerConfig,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<Option<ServerHandle>, ServerError> {
    if cancel.as_ref().is_some_and(|rx| *rx.borrow()) {
        return Ok(None);
    }
    mesh_execution::raise_nofile_limit();
    let data_lock = acquire_data_dir_lock(&config.data_dir).map_err(ServerError::Runtime)?;
    logging::attach_log_file(&config.data_dir);
    let mut rollback = StartupRollback::new(config.data_dir.clone(), data_lock);
    let res = match cancel {
        Some(mut rx) => {
            let inner = start_server_inner(config, &mut rollback);
            tokio::pin!(inner);
            tokio::select! {
                biased;
                _ = async {
                    if rx.wait_for(|v| *v).await.is_err() {
                        std::future::pending::<()>().await;
                    }
                } => None,
                res = &mut inner => Some(res),
            }
        }
        None => Some(start_server_inner(config, &mut rollback).await),
    };
    match res {
        Some(Ok(server)) => Ok(Some(server)),
        Some(Err(err)) => {
            rollback.rollback().await;
            Err(err)
        }
        None => {
            rollback.rollback().await;
            Ok(None)
        }
    }
}

async fn start_server_inner(
    config: ServerConfig,
    rollback: &mut StartupRollback,
) -> Result<ServerHandle, ServerError> {
    let store = Arc::new(
        SqliteStore::open(&config.data_dir)
            .await
            .map_err(|err| ServerError::Storage(err.to_string()))?,
    );
    rollback.store = Some(Arc::clone(&store));

    let enable_mock = config.drivers != DriverSet::Native;
    let fs = Arc::new(LocalFileSystem::with_data_dir(config.data_dir.clone()));
    let git = Arc::new(LocalGitOps::with_data_dir(config.data_dir.clone()));
    let mut providers = ProviderRegistry::with_cache_dir(config.data_dir.clone());
    if config.drivers != DriverSet::MockOnly {
        providers.register(Arc::new(CodexDriver::new()));
        providers.register(Arc::new(ClaudeDriver::new()));
        providers.register(Arc::new(AgyDriver::new()));
    }
    if enable_mock {
        providers.register(Arc::new(MockDriver::new()));
    }
    let providers = Arc::new(providers);
    let sessions = Arc::new(SessionManager::new(
        Arc::clone(&store),
        Arc::clone(&providers),
        config.data_dir.clone(),
    ));
    rollback.sessions = Some(Arc::clone(&sessions));

    let team = TeamCoordinator::start(Arc::clone(&sessions), config.data_dir.clone()).await?;
    rollback.team = Some(Arc::clone(&team));

    let (ephemeral_tx, _) = tokio::sync::broadcast::channel(512);
    let bg_tasks = BackgroundTaskManager::new(ephemeral_tx.clone(), config.data_dir.clone());
    rollback.bg_tasks = Some(Arc::clone(&bg_tasks));
    let sessions_for_wake = Arc::downgrade(&sessions);
    bg_tasks.set_wake_callback(Arc::new(move |notice| {
        let Some(s) = sessions_for_wake.upgrade() else {
            return Box::pin(async { Err("会话管理器已退出".into()) });
        };
        Box::pin(async move {
            match s.send_system_message(&notice.session_id, notice.message).await {
                Ok(false) => Ok(()),
                Ok(true) | Err(SessionError::Busy) => Err("会话忙，等待重试".into()),
                Err(SessionError::Archived | SessionError::NotFound(_)) => {
                    tracing::info!(session_id = %notice.session_id, "会话已归档或不存在，结束后台任务唤醒投递");
                    Ok(())
                }
                Err(err) => Err(err.to_string()),
            }
        })
    }));
    let bg_for_idle = Arc::downgrade(&bg_tasks);
    sessions
        .set_idle_exempt_provider(Arc::new(move || {
            let bg = bg_for_idle.upgrade();
            Box::pin(async move {
                match bg {
                    Some(bg) => bg.active_task_session_ids().await,
                    None => std::collections::HashSet::new(),
                }
            })
        }))
        .await;
    let bg_mcp = BgMcpServer::start(Arc::clone(&bg_tasks), config.data_dir.clone())
        .await
        .map_err(ServerError::Runtime)?;
    rollback.bg_mcp = Some(Arc::clone(&bg_mcp));

    let web_preview = WebPreviewManager::new(config.data_dir.clone());
    // 注册动态绑定的内部回环 MCP 端口至 SSRF 禁访表（V50-946）。
    web_preview.add_blocked_loopback_port(team.listen_port());
    web_preview.add_blocked_loopback_port(bg_mcp.listen_port());
    rollback.web_preview = Some(web_preview.clone());
    let web_proxy = WebCdpProxy::start(web_preview.clone())
        .await
        .map_err(|err| ServerError::Runtime(err.to_string()))?;
    rollback.web_proxy = Some(Arc::clone(&web_proxy));

    let bg_mcp_for_team = Arc::downgrade(&bg_mcp);
    let bg_tasks_for_team = Arc::downgrade(&bg_tasks);
    let web_preview_for_team = web_preview.clone();
    team.set_child_archive_cleanup(Arc::new(move |child_id| {
        let bg_mcp = bg_mcp_for_team.upgrade();
        let bg_tasks = bg_tasks_for_team.upgrade();
        let web_preview = web_preview_for_team.clone();
        Box::pin(async move {
            if let (Some(bg_mcp), Some(bg_tasks)) = (bg_mcp, bg_tasks) {
                gateway::workspace::cleanup_child_resources(
                    &bg_mcp,
                    &bg_tasks,
                    &web_preview,
                    &child_id,
                )
                .await;
            }
        })
    }));

    let team_for_mcp = Arc::downgrade(&team);
    let bg_for_mcp = Arc::downgrade(&bg_mcp);
    let proxy_for_mcp = Arc::downgrade(&web_proxy);
    let web_preview_for_mcp = web_preview.clone();
    let data_dir_for_mcp = config.data_dir.clone();
    sessions
        .set_extra_mcp_provider(Arc::new(move |session, cwd, browser_mcp_enabled| {
            let mut list = team_for_mcp
                .upgrade()
                .map(|t| t.mcp_for_session(session))
                .unwrap_or_default();
            if !enable_mock {
                if let Some(bg_server) = bg_for_mcp
                    .upgrade()
                    .and_then(|bg| bg.mcp_for_session(&session.id, cwd.to_path_buf()))
                {
                    list.push(bg_server);
                }
                let owner_id = session.parent_id.as_deref().unwrap_or(&session.id);
                if session.parent_id.is_none()
                    && session.cwd.as_deref().is_some_and(|s| !s.trim().is_empty())
                {
                    web_preview_for_mcp.register_session_workspace(owner_id, cwd.to_path_buf());
                }
                if browser_mcp_enabled
                    && let Some(browser_server) = proxy_for_mcp
                        .upgrade()
                        .and_then(|proxy| proxy.mcp_for_owner(owner_id, &data_dir_for_mcp))
                {
                    list.push(browser_server);
                }
            }
            list
        }))
        .await;
    let team_auto = team.auto_approve_tool_checker();
    sessions
        .set_auto_approve_tool(Arc::new(move |session, name| {
            team_auto(session, name) || should_auto_approve_bg_tool(enable_mock, name)
        }))
        .await;

    let drivers = config.drivers;
    let providers_for_refresh = Arc::clone(&providers);
    let team_cleanup = Arc::clone(&team);
    let team_for_unarchive = Arc::downgrade(&team);
    let bg_cleanup = Arc::clone(&bg_mcp);
    let proxy_cleanup = Arc::clone(&web_proxy);
    let web_preview_for_port = web_preview.clone();
    let mut server = gateway::serve(
        GatewayConfig {
            bind_addr: config.bind_addr,
            data_dir: config.data_dir,
            node_name: config.node_name,
        },
        GatewayDeps {
            store: Arc::clone(&store),
            fs,
            git,
            providers,
            sessions: Arc::clone(&sessions),
            ephemeral_tx,
            web_preview,
            web_proxy: Some(Arc::clone(&web_proxy)),
            bg_tasks: Arc::clone(&bg_tasks),
            bg_mcp: Arc::clone(&bg_mcp),
            detached_tasks: Arc::clone(&rollback.detached_tasks),
            cancel_flag: Arc::clone(&rollback.cancel_flag),
            on_session_unarchived: Some(Arc::new(move |session_id| {
                if let Some(t) = team_for_unarchive.upgrade() {
                    t.allow_session_token(session_id);
                }
            })),
            shutdown_notifiers: vec![team.shutdown_handle(), web_proxy.shutdown_handle()],
            on_shutdown: vec![
                Box::new(move || team_cleanup.begin_shutdown()),
                Box::new(move || bg_cleanup.cleanup_all_tokens()),
                Box::new(move || proxy_cleanup.cleanup_all_tokens()),
            ],
        },
    )
    .await?;
    // 注册实际绑定的网关监听端口（包括 `127.0.0.1:0` 动态分配端口）至 SSRF 禁访表（V50-946）。
    if let Ok(addr) = server.listen_addr.parse::<std::net::SocketAddr>() {
        web_preview_for_port.add_blocked_loopback_port(addr.port());
    }

    let Some(inner_done) = server.done_rx.take() else {
        server.shutdown();
        return Err(ServerError::Runtime("网关未返回停机完成通道".into()));
    };
    if drivers != DriverSet::MockOnly {
        providers_for_refresh.spawn_background_refresh();
    }
    let Some((data_dir, data_lock)) = rollback.disarm_into_lock() else {
        server.shutdown();
        let _ = tokio::time::timeout(SHUTDOWN_WAIT_TIMEOUT, inner_done).await;
        return Err(ServerError::Runtime("数据目录独占锁状态异常".into()));
    };
    // 将独占锁与搜索收尾托管到 gateway::serve 停机完成链路：
    // 无论走 shutdown_async、shutdown 还是直接 Drop，DataDirLock 绝不在停机收尾完成前提前释放。
    let (outer_tx, outer_rx) = oneshot::channel();
    let store_for_shutdown = Arc::clone(&store);
    tokio::spawn(async move {
        let _lock = data_lock;
        let _ = inner_done.await;
        store_for_shutdown.close().await;
        drop(store_for_shutdown);
        logging::detach_log_file(&data_dir);
        drop(_lock);
        let _ = outer_tx.send(());
    });
    server.done_rx = Some(outer_rx);
    Ok(server)
}

/// 供 `mesh-server mcp-bridge` 子命令调用的统一入口，避免 `main.rs` 直调 `team` 深层内部模块。
pub async fn run_mcp_bridge(addr: &str, token: &str) -> Result<(), String> {
    team::run_mcp_bridge(addr, token).await
}

/// 供 `mesh-server bg-mcp` 子命令调用的统一入口：向各家 Agent 暴露 `mesh_bg` 后台托管与定时唤醒能力。
pub async fn run_bg_mcp(addr: &str, token: &str) -> Result<(), String> {
    workspace::run_bg_mcp(addr, token).await
}

/// 供 `mesh-server browser-mcp` 子命令调用的统一入口：对外暴露标准 `@playwright/mcp`，经 Hub 回环 CDP 代理操作隔离 Chrome。
pub async fn run_browser_mcp(data_dir: &Path, cdp_endpoint: &str) -> Result<(), String> {
    workspace::browser_mcp::run_browser_mcp(data_dir, cdp_endpoint).await
}

/// 运行期解析服务端对外汇报的应用版本号（与内部 crate 固定版本解耦，避免改发版号触发全仓重编）。
/// 优先级：`MESHAGENT_APP_VERSION` 环境变量 -> 同应用包 `../Info.plist` -> 编译期注入的 `MESHAGENT_BUILD_VERSION`。
pub fn server_version() -> String {
    if let Ok(raw) = std::env::var("MESHAGENT_APP_VERSION") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(plist_path) = exe
            .parent()
            .and_then(Path::parent)
            .map(|contents| contents.join("Info.plist"))
        && let Ok(plist) = std::fs::read_to_string(plist_path)
        && let Some(ver) = parse_plist_short_version(&plist)
    {
        return ver;
    }
    env!("MESHAGENT_BUILD_VERSION").to_owned()
}

/// 仅在 `mesh_bg` 实际挂载时才免审安全后台工具，避免 `--enable-mock` 下同名外部工具绕过审批。
fn should_auto_approve_bg_tool(enable_mock: bool, name: &str) -> bool {
    !enable_mock && is_safe_bg_tool(name)
}

fn parse_plist_short_version(plist: &str) -> Option<String> {
    let after_key = plist.split_once("<key>CFBundleShortVersionString</key>")?.1;
    let after_open = after_key.split_once("<string>")?.1;
    let value = after_open.split_once("</string>")?.0.trim();
    (!value.is_empty() && !value.contains('<')).then(|| value.to_owned())
}

#[cfg(test)]
#[path = "version_tests.rs"]
mod version_tests;
