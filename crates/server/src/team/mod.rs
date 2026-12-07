//! 子会话编组调度、审批与提问路由、无输出看门狗及内置总控 MCP 服务。
//!
//! 位于服务端上层，与 `gateway` 互不依赖，仅向下调用 `sessions`、`storage` 与 `workspace::GitOps`。

mod events;
pub mod mcp_bridge;
mod rpc;
mod scheduler;
mod tools;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ExternalMcpServer, Session};
use tokio::sync::{Mutex, Notify};
use uuid::Uuid;

use crate::ServerError;
use crate::sessions::{ExtraMcpProvider, SessionManager};
use crate::team::scheduler::TeamState;
use crate::workspace::GitOps;

/// 内置总控 MCP 保留名称（禁止外部 MCP 冲突）。
pub const TEAM_MCP_NAME: &str = "mesh_team";
/// 子会话待父会话裁决的默认超时时长（90 秒无响应自动升级上报给人）。
pub const DEFAULT_ESCALATION_TIMEOUT: Duration = Duration::from_secs(90);
const DEFAULT_WATCHDOG_INTERVAL: Duration = Duration::from_secs(15);

/// 子会话编组总控协调器。
pub struct TeamCoordinator {
    sessions: Arc<SessionManager>,
    git: Arc<dyn GitOps>,
    data_dir: PathBuf,
    rpc_addr: SocketAddr,
    rpc_token: String,
    escalation_timeout: Duration,
    state: Arc<Mutex<TeamState>>,
    shutdown: Arc<Notify>,
}

impl TeamCoordinator {
    /// 启动总控协调器（本机环回 RPC 监听、事件监听与无输出看门狗）。
    pub async fn start(
        sessions: Arc<SessionManager>,
        git: Arc<dyn GitOps>,
        data_dir: PathBuf,
    ) -> Result<Arc<Self>, ServerError> {
        let escalation_secs = std::env::var("MESHAGENT_TEAM_ESCALATION_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&v| v > 0);
        let escalation_timeout = escalation_secs
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_ESCALATION_TIMEOUT);
        Self::start_with_timing(
            sessions,
            git,
            data_dir,
            escalation_timeout,
            DEFAULT_WATCHDOG_INTERVAL,
        )
        .await
    }

    pub(crate) async fn start_with_timing(
        sessions: Arc<SessionManager>,
        git: Arc<dyn GitOps>,
        data_dir: PathBuf,
        escalation_timeout: Duration,
        watchdog_interval: Duration,
    ) -> Result<Arc<Self>, ServerError> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|err| ServerError::Runtime(format!("绑定总控环回端口失败: {err}")))?;
        let rpc_addr = listener
            .local_addr()
            .map_err(|err| ServerError::Runtime(format!("读取总控环回端口失败: {err}")))?;
        let rpc_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let coord = Arc::new(Self {
            sessions,
            git,
            data_dir,
            rpc_addr,
            rpc_token,
            escalation_timeout,
            state: Arc::new(Mutex::new(TeamState::default())),
            shutdown: Arc::new(Notify::new()),
        });

        let rpc_coord = Arc::clone(&coord);
        let rpc_stop = Arc::clone(&coord.shutdown);
        tokio::spawn(async move {
            rpc::serve_loopback(listener, rpc_coord, rpc_stop).await;
        });

        let ev_coord = Arc::clone(&coord);
        let ev_stop = Arc::clone(&coord.shutdown);
        tokio::spawn(async move {
            events::run_event_loop(ev_coord, ev_stop).await;
        });

        let wd_coord = Arc::clone(&coord);
        let wd_stop = Arc::clone(&coord.shutdown);
        tokio::spawn(async move {
            events::run_watchdog_loop(wd_coord, watchdog_interval, wd_stop).await;
        });

        Ok(coord)
    }

    /// 返回给 `SessionManager` 注入的会话级总控 MCP 提供器。
    pub fn extra_mcp_provider(self: &Arc<Self>) -> ExtraMcpProvider {
        let coord = Arc::clone(self);
        Arc::new(move |session: &Session| coord.mcp_for_session(session))
    }

    /// 仅对配置了非空编组的顶层会话挂载内置总控 MCP；子会话绝不挂载，从能力边界封死嵌套孙会话。
    pub fn mcp_for_session(&self, session: &Session) -> Vec<ExternalMcpServer> {
        if session.parent_id.is_some() || session.roster.is_empty() {
            return Vec::new();
        }
        let Ok(exe) = std::env::current_exe() else {
            return Vec::new();
        };
        vec![ExternalMcpServer {
            name: TEAM_MCP_NAME.to_owned(),
            command: exe.to_string_lossy().into_owned(),
            args: vec![
                "mcp-bridge".to_owned(),
                "--addr".to_owned(),
                self.rpc_addr.to_string(),
                "--session".to_owned(),
                session.id.clone(),
            ],
            env: vec![("MESHAGENT_TEAM_TOKEN".to_owned(), self.rpc_token.clone())],
        }]
    }

    /// 供内部测试或总控桥接直接调用工具入口。
    pub async fn call_tool(
        self: &Arc<Self>,
        parent_id: &str,
        tool: &str,
        args: &serde_json::Value,
    ) -> Result<String, String> {
        tools::call_tool(self, parent_id, tool, args).await
    }

    /// 本机环回总控 RPC 地址（供测试与诊断读取）。
    pub fn rpc_addr(&self) -> SocketAddr {
        self.rpc_addr
    }

    /// 本机环回总控鉴权口令（供测试使用）。
    pub fn rpc_token(&self) -> &str {
        &self.rpc_token
    }

    /// 返回可用于统一停机的通知句柄。
    pub fn shutdown_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.shutdown)
    }

    /// 停止总控后台监听与看门狗任务。
    pub fn shutdown(&self) {
        self.shutdown.notify_waiters();
    }
}

#[cfg(test)]
mod tests;
