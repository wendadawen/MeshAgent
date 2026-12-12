//! 子会话编组调度、审批与提问路由、无输出看门狗及内置总控 MCP 服务。
//!
//! 位于服务端上层，与 `gateway` 互不依赖，仅向下调用 `sessions`、`storage` 与 `workspace::GitOps`。

mod events;
pub(crate) mod mcp_bridge;
mod rpc;
mod scheduler;
mod schema;
mod state;
mod tools;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mesh_protocol::{ExternalMcpServer, Session};
use tokio::sync::{Mutex, Notify};
use uuid::Uuid;

use crate::ServerError;
use crate::sessions::{ExtraMcpProvider, SessionManager, ToolAutoApproveChecker};
use crate::team::state::TeamState;
use crate::workspace::GitOps;

/// 内置总控 MCP 保留名称（禁止外部 MCP 冲突）。
pub const TEAM_MCP_NAME: &str = "mesh_team";
pub(super) const HISTORY_MCP_NAME: &str = "mesh_history";
pub(super) const HISTORY_TOOL: &str = "mesh_history_read";
/// 子会话待父会话裁决的默认超时时长（90 秒无响应自动升级上报给人）。
pub const DEFAULT_ESCALATION_TIMEOUT: Duration = Duration::from_secs(90);
const DEFAULT_WATCHDOG_INTERVAL: Duration = Duration::from_secs(15);

/// 每个顶层父会话独立绑定的环回鉴权令牌簿（彻底杜绝跨父会话越权与子会话冒充）。
#[derive(Default)]
struct SessionTokenBook {
    by_parent: HashMap<String, SessionToken>,
}

struct SessionToken {
    value: String,
    file: PathBuf,
    history_only: bool,
}

/// 子会话编组总控协调器。
pub struct TeamCoordinator {
    sessions: Arc<SessionManager>,
    git: Arc<dyn GitOps>,
    data_dir: PathBuf,
    rpc_addr: SocketAddr,
    tokens: StdMutex<SessionTokenBook>,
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
        let coord = Arc::new(Self {
            sessions,
            git,
            data_dir,
            rpc_addr,
            tokens: StdMutex::new(SessionTokenBook::default()),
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

    /// 返回给 `SessionManager` 注入的内置总控工具免审校验器（精确白名单，零跨层硬编码）。
    pub fn auto_approve_tool_checker(self: &Arc<Self>) -> ToolAutoApproveChecker {
        Arc::new(schema::is_builtin_team_tool)
    }

    /// 仅对配置了非空编组的顶层会话挂载内置总控 MCP；子会话绝不挂载，从能力边界封死嵌套孙会话。
    ///
    /// 每个父会话使用独立高熵令牌并写入 `0o600` 私有文件，避免令牌进入 CLI `argv` 或进程 `env`。
    pub fn mcp_for_session(&self, session: &Session) -> Vec<ExternalMcpServer> {
        if session.roster.is_empty() {
            return Vec::new();
        }
        self.session_bridge(session)
    }

    /// 未编组的顶层会话只获得查阅工具，不获得子任务调度能力。子会话不继承任何令牌。
    pub(crate) fn session_bridge(&self, session: &Session) -> Vec<ExternalMcpServer> {
        if session.archived || session.parent_id.is_some() {
            return Vec::new();
        }
        let history_only = session.roster.is_empty();
        let Ok(exe) = std::env::current_exe() else {
            return Vec::new();
        };
        let Some(token_path) = self.ensure_session_token_file(&session.id, history_only) else {
            return Vec::new();
        };
        let mut args = vec![
            "mcp-bridge".to_owned(),
            "--addr".to_owned(),
            self.rpc_addr.to_string(),
            "--token-file".to_owned(),
            token_path.to_string_lossy().into_owned(),
        ];
        if history_only {
            args.push("--history-only".into());
        }
        vec![ExternalMcpServer {
            name: if history_only {
                HISTORY_MCP_NAME
            } else {
                TEAM_MCP_NAME
            }
            .to_owned(),
            command: exe.to_string_lossy().into_owned(),
            args,
            env: Vec::new(),
        }]
    }

    /// 为指定顶层父会话签发或复用独立令牌，并持久化至 `0o600` 私有文件。
    fn ensure_session_token_file(&self, parent_id: &str, history_only: bool) -> Option<PathBuf> {
        let mut book = self.tokens.lock().ok()?;
        if let Some(token) = book.by_parent.get(parent_id)
            && token.history_only == history_only
            && write_private_token(&token.file, &token.value).is_ok()
        {
            return Some(token.file.clone());
        }
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let path = token_file_path(&self.data_dir, parent_id);
        if write_private_token(&path, &token).is_err() {
            return None;
        }
        book.by_parent.insert(
            parent_id.to_owned(),
            SessionToken {
                value: token,
                file: path.clone(),
                history_only,
            },
        );
        Some(path)
    }

    /// 按恒定时间比对令牌反查其唯一绑定的 `parent_id`，防止任意伪造 `session_id`。
    pub(super) fn resolve_parent_by_token(&self, candidate: &str, tool: &str) -> Option<String> {
        if candidate.is_empty() {
            return None;
        }
        let book = self.tokens.lock().ok()?;
        let mut matched: Option<String> = None;
        for (parent_id, token) in &book.by_parent {
            if ct_eq(token.value.as_bytes(), candidate.as_bytes())
                && (!token.history_only || tool == HISTORY_TOOL)
            {
                matched = Some(parent_id.clone());
            }
        }
        matched
    }

    /// 父会话归档或清空编组时立即吊销其独立总控令牌并删除磁盘凭据文件。
    pub(super) fn revoke_stale_token(&self, session: &Session) {
        if let Ok(mut book) = self.tokens.lock()
            && book
                .by_parent
                .get(&session.id)
                .is_some_and(|t| session.archived || t.history_only != session.roster.is_empty())
            && let Some(token) = book.by_parent.remove(&session.id)
        {
            let _ = std::fs::remove_file(token.file);
        }
    }

    /// 为测试签发指定父会话的独立总控令牌。
    pub fn issue_session_token(&self, parent_id: &str) -> Option<String> {
        let _ = self.ensure_session_token_file(parent_id, false)?;
        let book = self.tokens.lock().ok()?;
        book.by_parent
            .get(parent_id)
            .map(|token| token.value.clone())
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

    /// 返回可用于统一停机的通知句柄。
    pub fn shutdown_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.shutdown)
    }

    /// 停止总控后台监听与看门狗任务并清理运行时令牌文件。
    pub fn shutdown(&self) {
        self.shutdown.notify_waiters();
        if let Ok(mut book) = self.tokens.lock() {
            for (_, token) in book.by_parent.drain() {
                let _ = std::fs::remove_file(token.file);
            }
        }
    }
}

fn token_file_path(data_dir: &Path, parent_id: &str) -> PathBuf {
    data_dir
        .join("runtime")
        .join(format!("team-{parent_id}.token"))
}

fn write_private_token(path: &Path, token: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let tmp = path.with_extension(format!("tmp-{}", Uuid::new_v4().simple()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    file.write_all(token.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests;
