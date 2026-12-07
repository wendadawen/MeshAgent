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

use std::path::PathBuf;
use std::sync::Arc;

use mesh_protocol::ServerInfo;
use mesh_providers::{
    AgyDriver, ClaudeDriver, CodexDriver, CursorDriver, MockDriver, ProviderRegistry,
};
use thiserror::Error;
use tokio::sync::{Notify, oneshot};

use crate::gateway::GatewayConfig;
use crate::sessions::SessionManager;
use crate::storage::SqliteStore;
use crate::team::TeamCoordinator;
use crate::workspace::{LocalFileSystem, LocalGitOps};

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

/// 启动后台服务的配置参数。
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// 监听地址（默认 `0.0.0.0:39771`，测试可传 `127.0.0.1:0` 自动分配端口）。
    pub bind_addr: String,
    /// 本地数据目录（存放 SQLite 数据库、日志、服务发现与首次配对码文件）。
    pub data_dir: PathBuf,
    /// Hub 默认名称（未在 Hub 设置里改过名时使用，默认取电脑名）。
    pub node_name: String,
    /// 是否注册确定性 `mock` 驱动（用于端到端自动化测试）。
    pub enable_mock_provider: bool,
}

/// 已启动的后台服务句柄（支持获取真实监听地址、等待停止请求与优雅关闭）。
pub struct ServerHandle {
    pub listen_addr: String,
    pub ws_url: String,
    pub pub_key: String,
    pub info: ServerInfo,
    stop_request: Arc<Notify>,
    team_stop: Option<Arc<Notify>>,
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
    let fs = Arc::new(LocalFileSystem::new());
    let git: Arc<dyn workspace::GitOps> = Arc::new(LocalGitOps::new());
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(CursorDriver::new()));
    providers.register(Arc::new(CodexDriver::new()));
    providers.register(Arc::new(ClaudeDriver::new()));
    providers.register(Arc::new(AgyDriver::new()));
    if config.enable_mock_provider {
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
    sessions
        .set_extra_mcp_provider(team.extra_mcp_provider())
        .await;
    sessions
        .set_auto_approve_tool(team.auto_approve_tool_checker())
        .await;

    let mut handle = gateway::serve(
        GatewayConfig {
            bind_addr: config.bind_addr,
            data_dir: config.data_dir,
            node_name: config.node_name,
        },
        store,
        fs,
        git,
        providers,
        sessions,
    )
    .await?;
    handle.team_stop = Some(team.shutdown_handle());
    Ok(handle)
}

/// 供 `mesh-server mcp-bridge` 子命令调用的统一入口，避免 `main.rs` 直调 `team` 深层内部模块。
pub async fn run_mcp_bridge(addr: &str, token: &str) -> Result<(), String> {
    team::mcp_bridge::run_mcp_bridge(addr, token).await
}
