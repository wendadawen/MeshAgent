//! 对话内协作总控与历史查阅内置 MCP 服务。
//!
//! 位于服务端上层，与 `gateway` 互不依赖，仅向下调用 `sessions` 抽象接口。
//! 协作派工仅认 Hub 全局独立授权（`delegated_models`），不再维护会话编组、并发槽、排队、看门狗或自动 Git 管理。

mod events;
pub(crate) mod mcp_bridge;
mod questions;
mod rpc;
mod schema;
mod tools;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mesh_protocol::{ExternalMcpServer, Session};
use tokio::sync::{Mutex, Notify};
use uuid::Uuid;

use crate::ServerError;
use crate::sessions::{ExtraMcpProvider, SessionManager, ToolAutoApproveChecker};

/// 内置总控 MCP 保留名称（禁止外部 MCP 冲突）。
pub const TEAM_MCP_NAME: &str = "mesh_team";
pub(super) const HISTORY_MCP_NAME: &str = "mesh_history";
pub(super) const HISTORY_TOOL: &str = "mesh_history_read";
/// 子会话待父会话回答提问的默认超时时长（90 秒无响应自动上报给人）。
pub const DEFAULT_ESCALATION_TIMEOUT: Duration = Duration::from_secs(90);

const TITLE_PREVIEW_CHARS: usize = 32;

fn compact_inline(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = flat.chars().take(max_chars).collect();
    if flat.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// 每个顶层父会话独立绑定的环回鉴权令牌簿（杜绝跨父会话越权与子会话冒充）。
#[derive(Default)]
struct SessionTokenBook {
    by_parent: HashMap<String, SessionToken>,
}

struct SessionToken {
    value: String,
    file: PathBuf,
    history_only: bool,
}

/// 对话内协作总控协调器。
pub struct TeamCoordinator {
    sessions: Arc<SessionManager>,
    data_dir: PathBuf,
    rpc_addr: SocketAddr,
    tokens: StdMutex<SessionTokenBook>,
    delegation_enabled: Arc<AtomicBool>,
    /// 串行化全局派工授权刷新，并记录会话侧最近已同步的 MCP 入口模式（`true` = `mesh_team`）。
    delegation_refresh: Mutex<bool>,
    escalation_timeout: Duration,
    questions: Mutex<questions::QuestionBook>,
    /// 串行化事件滞后对账，并折叠连续滞后期间的重复调度。
    reconcile_lock: Mutex<()>,
    reconcile_pending: AtomicBool,
    shutdown: Arc<Notify>,
}

impl TeamCoordinator {
    /// 启动总控协调器（本机环回 RPC 监听与事件循环）。
    pub async fn start(
        sessions: Arc<SessionManager>,
        data_dir: PathBuf,
    ) -> Result<Arc<Self>, ServerError> {
        let escalation_timeout = std::env::var("MESHAGENT_TEAM_ESCALATION_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&v| v > 0)
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_ESCALATION_TIMEOUT);
        Self::start_with_escalation_timeout(sessions, data_dir, escalation_timeout).await
    }

    pub(crate) async fn start_with_escalation_timeout(
        sessions: Arc<SessionManager>,
        data_dir: PathBuf,
        escalation_timeout: Duration,
    ) -> Result<Arc<Self>, ServerError> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|err| ServerError::Runtime(format!("绑定总控环回端口失败: {err}")))?;
        let rpc_addr = listener
            .local_addr()
            .map_err(|err| ServerError::Runtime(format!("读取总控环回端口失败: {err}")))?;
        // 先订阅再读取初始授权，避免启动窗口内漏掉设置变更广播。
        let event_rx = sessions.subscribe();
        let initial_enabled = sessions
            .delegated_models()
            .await
            .map(|m| !m.is_empty())
            .unwrap_or(false);
        let coord = Arc::new(Self {
            sessions,
            data_dir,
            rpc_addr,
            tokens: StdMutex::new(SessionTokenBook::default()),
            delegation_enabled: Arc::new(AtomicBool::new(initial_enabled)),
            delegation_refresh: Mutex::new(initial_enabled),
            escalation_timeout,
            questions: Mutex::new(questions::QuestionBook::default()),
            reconcile_lock: Mutex::new(()),
            reconcile_pending: AtomicBool::new(false),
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
            events::run_event_loop(ev_coord, event_rx, ev_stop).await;
        });

        Ok(coord)
    }

    /// 返回给 `SessionManager` 注入的会话级内置 MCP 提供器。
    pub fn extra_mcp_provider(self: &Arc<Self>) -> ExtraMcpProvider {
        let coord = Arc::clone(self);
        Arc::new(move |session: &Session| coord.mcp_for_session(session))
    }

    /// 返回给 `SessionManager` 注入的内置总控工具免审校验器（精确白名单，零跨层硬编码）。
    pub fn auto_approve_tool_checker(self: &Arc<Self>) -> ToolAutoApproveChecker {
        let enabled = Arc::clone(&self.delegation_enabled);
        Arc::new(move |session: &Session, name: &str| {
            schema::is_builtin_team_tool(session, name, enabled.load(Ordering::SeqCst))
        })
    }

    /// 串行刷新全局派工授权并在锁内读取最新配置；
    /// 仅在内置 MCP 入口模式（`mesh_team` ↔ `mesh_history`）真实变化时触发会话重载。
    pub async fn refresh_delegation(&self) -> bool {
        let mut mounted_enabled = self.delegation_refresh.lock().await;
        let enabled = self
            .sessions
            .delegated_models()
            .await
            .map(|m| !m.is_empty())
            .unwrap_or(false);
        self.apply_delegation_flag(enabled);
        if *mounted_enabled != enabled {
            self.sessions.mark_all_mcp_dirty().await;
            *mounted_enabled = enabled;
        }
        enabled
    }

    /// 工具异步查库发现结果与当前缓存不一致时，仅调度串行重刷收敛，
    /// 绝不直接拿未加锁的过期查询结果反向覆盖最新授权状态。
    pub(super) fn sync_delegation_flag(self: &Arc<Self>, enabled: bool) {
        if self.delegation_enabled.load(Ordering::SeqCst) == enabled {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let coord = Arc::clone(self);
            handle.spawn(async move {
                let _ = coord.refresh_delegation().await;
            });
        }
    }

    /// 在持有令牌簿锁期间原子更新授权标志并吊销模式不匹配的旧令牌，避免与签发竞态。
    fn apply_delegation_flag(&self, enabled: bool) {
        let history_only = !enabled;
        let Ok(mut book) = self.tokens.lock() else {
            self.delegation_enabled.store(enabled, Ordering::SeqCst);
            return;
        };
        self.delegation_enabled.store(enabled, Ordering::SeqCst);
        let stale_ids: Vec<String> = book
            .by_parent
            .iter()
            .filter(|(_, token)| token.history_only != history_only)
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale_ids {
            if let Some(token) = book.by_parent.remove(&id) {
                let _ = std::fs::remove_file(token.file);
            }
        }
    }

    /// 仅对顶层未归档会话挂载内置桥接：有全局派工授权时挂 `mesh_team`，否则降级 `mesh_history`。
    /// 子会话绝不挂载，从能力边界封死嵌套孙会话。
    pub fn mcp_for_session(&self, session: &Session) -> Vec<ExternalMcpServer> {
        if session.archived || session.parent_id.is_some() {
            return Vec::new();
        }
        let Ok(exe) = std::env::current_exe() else {
            return Vec::new();
        };
        let Some((token_path, history_only)) = self.ensure_session_token_file(&session.id) else {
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

    /// 为指定顶层父会话按当前生效授权签发或复用独立令牌，并持久化至 `0o600` 私有文件。
    fn ensure_session_token_file(&self, parent_id: &str) -> Option<(PathBuf, bool)> {
        let mut book = self.tokens.lock().ok()?;
        let history_only = !self.delegation_enabled.load(Ordering::SeqCst);
        if let Some(token) = book.by_parent.get(parent_id)
            && token.history_only == history_only
            && write_private_token(&token.file, &token.value).is_ok()
        {
            return Some((token.file.clone(), history_only));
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
        Some((path, history_only))
    }

    /// 按恒定时间比对令牌反查其唯一绑定的 `parent_id`，防止任意伪造 `session_id` 或越权调用。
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

    /// 返回当前已签发令牌的父会话 ID 快照（供滞后对账清理已归档会话令牌）。
    pub(super) fn token_parent_ids(&self) -> Vec<String> {
        self.tokens
            .lock()
            .map(|book| book.by_parent.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// 父会话归档时立即吊销其独立令牌并删除磁盘凭据文件。
    pub(super) fn revoke_session_token(&self, parent_id: &str) {
        if let Ok(mut book) = self.tokens.lock()
            && let Some(token) = book.by_parent.remove(parent_id)
        {
            let _ = std::fs::remove_file(token.file);
        }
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

    /// 停止总控后台监听并清理运行时令牌文件。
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
