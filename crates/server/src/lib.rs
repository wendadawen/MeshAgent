//! MeshAgent 电脑端后台主服务（Mac / Windows / Linux 通用）。
//!
//! 内部严格三层单向无环：
//! - 底座：`storage`、`workspace`（互不依赖）；
//! - 核心：`sessions`（仅依赖 `storage` 与 `providers` 抽象接口）；
//! - 上层：`gateway` 与 `team`（互不调用，仅向下组装）。

pub mod gateway;
pub mod logging;
pub mod sessions;
pub mod storage;
pub mod team;
pub mod workspace;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mesh_protocol::{ExternalMcpServer, ServerInfo};
use mesh_providers::{
    AgyDriver, ClaudeDriver, CodexDriver, CursorDriver, MockDriver, ProviderRegistry,
};
use thiserror::Error;
use tokio::sync::{Notify, oneshot};

use crate::gateway::GatewayConfig;
use crate::sessions::SessionManager;
use crate::storage::{SqliteStore, Store};
use crate::team::TeamCoordinator;
use crate::workspace::{
    BackgroundTaskManager, BgMcpServer, LocalFileSystem, LocalGitOps, WebCdpProxy,
    WebPreviewManager, is_safe_bg_tool,
};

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
    stop_request: Arc<Notify>,
    team_stop: Option<Arc<Notify>>,
    bg_stop: Option<Arc<Notify>>,
    web_proxy_stop: Option<Arc<Notify>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    done_rx: Option<oneshot::Receiver<()>>,
    discovery_path: Option<PathBuf>,
    pid: u32,
}

impl ServerHandle {
    /// 等待某个管理员 Link 发出「停止 Hub」请求。
    pub async fn stop_requested(&self) {
        self.stop_request.notified().await;
    }

    /// 通知后台服务停止，并安全清理属于本进程的服务发现文件。
    pub fn shutdown(mut self) {
        if let Some(stop) = self.team_stop.take() {
            stop.notify_waiters();
        }
        if let Some(stop) = self.bg_stop.take() {
            stop.notify_waiters();
        }
        if let Some(stop) = self.web_proxy_stop.take() {
            stop.notify_waiters();
        }
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(path) = self.discovery_path.take() {
            gateway::remove_discovery_if_owned(&path, self.pid);
        }
    }

    /// 异步等待监听关闭与全部常驻 Agent 子进程优雅回收（最多 4 秒）。
    pub async fn shutdown_async(mut self) {
        if let Some(stop) = self.team_stop.take() {
            stop.notify_waiters();
        }
        if let Some(stop) = self.bg_stop.take() {
            stop.notify_waiters();
        }
        if let Some(stop) = self.web_proxy_stop.take() {
            stop.notify_waiters();
        }
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(done) = self.done_rx.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(4), done).await;
        }
        if let Some(path) = self.discovery_path.take() {
            gateway::remove_discovery_if_owned(&path, self.pid);
        }
    }
}

/// 唯一装配入口：组装存储、工作区、厂商驱动、会话引擎与网关并开始监听。
pub async fn start_server(config: ServerConfig) -> Result<ServerHandle, ServerError> {
    let store = Arc::new(
        SqliteStore::open(&config.data_dir)
            .await
            .map_err(|err| ServerError::Storage(err.to_string()))?,
    );
    let enable_mock = config.drivers != DriverSet::Native;
    if !enable_mock {
        seed_default_browser_mcp(store.as_ref(), &config.data_dir).await;
    }
    let fs = Arc::new(LocalFileSystem::with_data_dir(config.data_dir.clone()));
    let git: Arc<dyn workspace::GitOps> =
        Arc::new(LocalGitOps::with_data_dir(config.data_dir.clone()));
    let mut providers = ProviderRegistry::new();
    if config.drivers != DriverSet::MockOnly {
        providers.register(Arc::new(CursorDriver::new()));
        providers.register(Arc::new(CodexDriver::new()));
        providers.register(Arc::new(ClaudeDriver::new()));
        providers.register(Arc::new(AgyDriver::new()));
    }
    if enable_mock {
        providers.register(Arc::new(MockDriver::new()));
    }
    let providers = Arc::new(providers);
    let sessions = Arc::new(SessionManager::new(
        Arc::clone(&store) as Arc<dyn storage::Store>,
        Arc::clone(&providers),
        config.data_dir.clone(),
    ));
    let team = TeamCoordinator::start(
        Arc::clone(&sessions),
        Arc::clone(&git),
        config.data_dir.clone(),
    )
    .await?;
    let (ephemeral_tx, _) = tokio::sync::broadcast::channel(512);
    let bg_tasks = BackgroundTaskManager::new(ephemeral_tx.clone(), config.data_dir.clone());
    let sessions_for_wake = Arc::clone(&sessions);
    bg_tasks.set_wake_callback(Arc::new(move |notice| {
        let s = Arc::clone(&sessions_for_wake);
        tokio::spawn(async move {
            let _ = s
                .send_system_message(&notice.session_id, notice.message)
                .await;
        });
    }));
    let bg_mcp = BgMcpServer::start(Arc::clone(&bg_tasks), config.data_dir.clone())
        .await
        .map_err(ServerError::Runtime)?;

    // 会话归档时自动取消其尚未完成的托管后台任务与定时器。
    {
        let mut rx = sessions.subscribe();
        let bg_for_archive = Arc::clone(&bg_tasks);
        let stop_bg = bg_tasks.shutdown_handle();
        tokio::spawn(async move {
            loop {
                let next = tokio::select! {
                    _ = stop_bg.notified() => break,
                    ev = rx.recv() => ev,
                };
                if let Ok(env) = next
                    && let mesh_protocol::Event::SessionUpdated { session } = env.event
                    && session.archived
                {
                    bg_for_archive.stop_for_session(&session.id).await;
                }
            }
        });
    }

    let web_preview = WebPreviewManager::new(config.data_dir.clone(), ephemeral_tx.clone());
    let web_proxy = WebCdpProxy::start(web_preview.clone())
        .await
        .map_err(|err| ServerError::Runtime(err.to_string()))?;
    let managed_browser_mcp = Arc::new(AtomicBool::new(
        has_managed_browser_mcp(store.as_ref()).await,
    ));

    let team_for_mcp = Arc::clone(&team);
    let bg_for_mcp = Arc::clone(&bg_mcp);
    let proxy_for_mcp = Arc::clone(&web_proxy);
    let browser_flag_for_mcp = Arc::clone(&managed_browser_mcp);
    let data_dir_for_mcp = config.data_dir.clone();
    sessions
        .set_extra_mcp_provider(Arc::new(move |session| {
            let mut list = if enable_mock {
                team_for_mcp.mcp_for_session(session)
            } else {
                team_for_mcp.session_bridge(session)
            };
            if !enable_mock {
                let owner_id = session.parent_id.as_deref().unwrap_or(&session.id);
                let cwd = session
                    .cwd
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| {
                        data_dir_for_mcp
                            .join("sessions")
                            .join(owner_id)
                            .join("workspace")
                    });
                if let Some(bg_server) = bg_for_mcp.mcp_for_session(&session.id, cwd) {
                    list.push(bg_server);
                }
                if browser_flag_for_mcp.load(Ordering::Relaxed)
                    && let Some(browser_server) =
                        proxy_for_mcp.mcp_for_owner(owner_id, &data_dir_for_mcp)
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
            team_auto(session, name) || is_safe_bg_tool(name)
        }))
        .await;

    let mut handle = gateway::serve(
        GatewayConfig {
            bind_addr: config.bind_addr,
            data_dir: config.data_dir,
            node_name: config.node_name,
        },
        Arc::clone(&store) as Arc<dyn storage::Store>,
        fs,
        git,
        providers,
        sessions,
        ephemeral_tx,
        web_preview,
        managed_browser_mcp,
        Arc::clone(&bg_tasks),
    )
    .await?;
    handle.team_stop = Some(team.shutdown_handle());
    handle.bg_stop = Some(bg_mcp.shutdown_handle());
    handle.web_proxy_stop = Some(web_proxy.shutdown_handle());
    let active_sessions: Vec<String> = match store.list_sessions(false, None).await {
        Ok(list) => list.into_iter().map(|s| s.id).collect(),
        Err(err) => {
            handle.shutdown();
            return Err(ServerError::Storage(err.to_string()));
        }
    };
    bg_tasks.restore(&active_sessions).await;
    Ok(handle)
}

/// 供 `mesh-server mcp-bridge` 子命令调用的统一入口，避免 `main.rs` 直调 `team` 深层内部模块。
pub async fn run_mcp_bridge(addr: &str, token: &str) -> Result<(), String> {
    team::mcp_bridge::run_mcp_bridge(addr, token, false).await
}

/// 单会话同样复用原有桥接通道，只公布查阅工具。
pub async fn run_history_bridge(addr: &str, token: &str) -> Result<(), String> {
    team::mcp_bridge::run_mcp_bridge(addr, token, true).await
}

/// 供 `mesh-server bg-mcp` 子命令调用的统一入口：向 4 家 Agent 暴露 `mesh_bg` 后台托管与定时唤醒能力。
pub async fn run_bg_mcp(addr: &str, token: &str) -> Result<(), String> {
    workspace::run_bg_mcp(addr, token).await
}

/// 供 `mesh-server browser-mcp` 子命令调用的统一入口：对外暴露标准 `@playwright/mcp`，按需拉起宿主机共享 Chrome。
pub async fn run_browser_mcp(data_dir: &Path, cdp_endpoint: Option<&str>) -> Result<(), String> {
    workspace::browser_mcp::run_browser_mcp(data_dir, cdp_endpoint).await
}

async fn has_managed_browser_mcp(store: &dyn Store) -> bool {
    store
        .list_external_mcps()
        .await
        .unwrap_or_default()
        .iter()
        .any(|m| {
            m.name.eq_ignore_ascii_case("browser")
                && m.args.first().map(String::as_str) == Some("browser-mcp")
        })
}

const DEFAULT_BROWSER_MCP_META_KEY: &str = "default_browser_mcp_v1";

/// 首次启动默认挂载 `browser` 外部 MCP（按需自动拉起宿主机共享 Chrome）；用户手动删除后不再强行恢复，升级时自动修正可执行路径。
async fn seed_default_browser_mcp(store: &dyn Store, data_dir: &Path) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let cmd = exe.to_string_lossy().into_owned();
    let desired = ExternalMcpServer {
        name: "browser".to_owned(),
        command: cmd.clone(),
        args: vec![
            "browser-mcp".to_owned(),
            "--data-dir".to_owned(),
            data_dir.to_string_lossy().into_owned(),
        ],
        env: Vec::new(),
    };
    let existing = store.list_external_mcps().await.unwrap_or_default();
    let existing_browser = existing.iter().find(|m| m.name == "browser");
    let seeded = store
        .get_meta(DEFAULT_BROWSER_MCP_META_KEY)
        .await
        .ok()
        .flatten()
        .as_deref()
        == Some("1");

    if seeded {
        // 若用户保留了默认 browser MCP，在应用路径变化（如重装/升级）时自动刷新二进制路径。
        if let Some(cur) = existing_browser
            && cur.args.first().map(String::as_str) == Some("browser-mcp")
            && cur != &desired
        {
            let _ = store.save_external_mcp(&desired).await;
        }
        return;
    }

    let should_install = match existing_browser {
        None => true,
        Some(cur) => cur.args.iter().any(|a| a.contains("@playwright/mcp")),
    };
    if should_install {
        let _ = store.save_external_mcp(&desired).await;
    }
    let _ = store.set_meta(DEFAULT_BROWSER_MCP_META_KEY, "1").await;
}
