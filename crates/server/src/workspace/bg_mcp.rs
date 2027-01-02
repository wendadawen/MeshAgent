//! `mesh_bg` 内置后台任务 MCP 桥接与环回 RPC 服务（跨 4 家 CLI 通用，零外部重进程）。

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mesh_protocol::ExternalMcpServer;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use crate::fs_util::ensure_runtime_subdir;
use crate::workspace::bg_tasks::BackgroundTaskManager;
use crate::workspace::bg_tasks::guard::{
    DEFAULT_MCP_OUTPUT_MAX_BYTES, IdempotencyCache, ReserveOutcome, validate_request_id,
    with_next_hint,
};
use crate::workspace::loopback_mcp::{
    BridgeResponse, StdioBridgeConfig, TokenBook, arm_shutdown, run_stdio_mcp_bridge,
    serve_loopback_rpc, sweep_orphan_tokens,
};

/// 内置后台任务 MCP 保留名称。
pub const BG_MCP_NAME: &str = "mesh_bg";

const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const BG_MCP_INSTRUCTIONS: &str = "MeshAgent Hub-managed background tasks and timers. Prefer mesh_bg_run for long builds, tests, or dev servers, and mesh_bg_timer for delayed checks instead of shell sleep. Tasks appear in the Tasks panel and automatically wake this session on completion.";

/// 仅对带显式 `mesh_bg` 服务前缀的只读查询、定时唤醒与停止取消免审；
/// 拒绝裸工具名回退（防止外部 MCP 注册同名工具绕过 `Ask` 审批）；`mesh_bg_run` 执行 Shell 命令始终需审批。
pub fn is_safe_bg_tool(tool_name: &str) -> bool {
    let low = tool_name.trim().to_ascii_lowercase();
    let Some(short) = low
        .strip_prefix("mcp__mesh_bg__")
        .or_else(|| low.strip_prefix("mcp_mesh_bg_"))
        .or_else(|| low.strip_prefix("mesh_bg:"))
        .or_else(|| low.strip_prefix("mesh_bg/"))
        .or_else(|| low.strip_prefix("mesh_bg."))
    else {
        return false;
    };
    matches!(
        short,
        "mesh_bg_list" | "mesh_bg_logs" | "mesh_bg_timer" | "mesh_bg_stop"
    )
}

/// 令牌簿、已吊销会话集与停机封禁闩锁共用同一把锁，彻底消除归档吊销与并发重签 `.token` 的竞态。
struct BgTokenState {
    closed: bool,
    revoked_sessions: HashSet<String>,
    book: TokenBook<PathBuf>,
}

/// Hub 侧环回 RPC 服务，承载各会话 `mesh-server bg-mcp` 桥接调用。
pub struct BgMcpServer {
    bg: Arc<BackgroundTaskManager>,
    data_dir: PathBuf,
    rpc_addr: SocketAddr,
    /// 会话令牌簿，元数据为该会话当前工作目录。
    tokens: StdMutex<BgTokenState>,
    /// 异步写工具短期幂等去重缓存（5 分钟 LRU，支持并发占位与总字节上限）。
    dedup: IdempotencyCache,
    /// 实例级停机信号：Drop 时立即触发以退出环回服务协程并释放端口。
    shutdown: Arc<Notify>,
}

impl BgMcpServer {
    pub async fn start(
        bg: Arc<BackgroundTaskManager>,
        data_dir: PathBuf,
    ) -> Result<Arc<Self>, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|err| format!("绑定后台任务环回端口失败: {err}"))?;
        let rpc_addr = listener
            .local_addr()
            .map_err(|err| format!("读取后台任务环回端口失败: {err}"))?;
        // 令牌只存在于内存：启动时准备目录并清扫遗留凭据；runtime 为软链等异常必须直接拒绝启动（BUG-235）。
        let sweep_dir = data_dir.clone();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let dir = ensure_runtime_subdir(&sweep_dir, Some("bg-tokens"))
                .map_err(|err| format!("初始化后台任务令牌目录失败: {err}"))?;
            sweep_orphan_tokens(&dir, "");
            Ok(())
        })
        .await
        .map_err(|err| format!("清扫后台任务遗留令牌失败: {err}"))??;
        let server = Arc::new(Self {
            bg: Arc::clone(&bg),
            data_dir,
            rpc_addr,
            tokens: StdMutex::new(BgTokenState {
                closed: false,
                revoked_sessions: HashSet::new(),
                book: TokenBook::default(),
            }),
            dedup: IdempotencyCache::default(),
            shutdown: Arc::new(Notify::new()),
        });
        let mut stopping = bg.subscribe_shutdown();
        let local_stop = arm_shutdown(&server.shutdown);
        let stop = async move {
            tokio::select! {
                _ = stopping.wait_for(|&stopped| stopped) => {}
                _ = local_stop => {}
            }
        };
        // 环回服务仅持弱引用，避免 Arc 强引用环使 Drop 不可达而泄漏端口与令牌文件（BUG-947）。
        let srv_weak = Arc::downgrade(&server);
        tokio::spawn(async move {
            let handler = {
                let w = srv_weak.clone();
                Arc::new(move |req: crate::workspace::loopback_mcp::BridgeRequest| {
                    let w = w.clone();
                    async move {
                        let Some(srv) = w.upgrade() else {
                            return BridgeResponse {
                                ok: false,
                                text: "后台任务服务已停止".into(),
                            };
                        };
                        match srv.resolve_session(&req.token) {
                            Some((sid, cwd)) => {
                                match srv.call_tool(&sid, cwd, &req.tool, &req.arguments).await {
                                    Ok(text) => BridgeResponse { ok: true, text },
                                    Err(text) => BridgeResponse { ok: false, text },
                                }
                            }
                            None => BridgeResponse {
                                ok: false,
                                text: "后台任务鉴权失败或令牌已失效".into(),
                            },
                        }
                    }
                })
            };
            serve_loopback_rpc(listener, stop, RPC_TIMEOUT, handler).await;
            if let Some(srv) = srv_weak.upgrade() {
                srv.cleanup_all_tokens();
            }
        });
        Ok(server)
    }

    /// 返回本机后台任务 MCP 回环监听端口（供 SSRF 禁访端口表注册，V50-946）。
    pub fn listen_port(&self) -> u16 {
        self.rpc_addr.port()
    }

    pub fn mcp_for_session(&self, session_id: &str, cwd: PathBuf) -> Option<ExternalMcpServer> {
        let exe = std::env::current_exe().ok()?;
        let token_path = self.ensure_cred(session_id, cwd)?;
        Some(ExternalMcpServer {
            name: BG_MCP_NAME.to_owned(),
            command: exe.to_string_lossy().into_owned(),
            args: vec![
                "bg-mcp".to_owned(),
                "--addr".to_owned(),
                self.rpc_addr.to_string(),
                "--token-file".to_owned(),
                token_path.to_string_lossy().into_owned(),
            ],
            env: Vec::new(),
        })
    }

    /// 吊销并回收指定会话的私有令牌文件与幂等缓存，同时置位会话封禁防止并发 `ensure_driver` 重签。
    pub fn revoke_session(&self, session_id: &str) {
        let mut state = crate::util::lock_unpoisoned(&self.tokens);
        state.revoked_sessions.insert(session_id.to_owned());
        state.book.revoke(session_id);
        drop(state);
        self.dedup.remove_session(session_id);
    }

    /// 取消归档会话时显式解除令牌签发封禁。
    pub fn reopen_session(&self, session_id: &str) {
        crate::util::lock_unpoisoned(&self.tokens)
            .revoked_sessions
            .remove(session_id);
    }

    /// 停机或析构时关闭签发闩锁并回收全部由本实例签发的私有令牌文件与幂等缓存。
    pub fn cleanup_all_tokens(&self) {
        let mut state = crate::util::lock_unpoisoned(&self.tokens);
        state.closed = true;
        state.book.revoke_all();
        drop(state);
        self.dedup.clear();
    }

    fn ensure_cred(&self, session_id: &str, cwd: PathBuf) -> Option<PathBuf> {
        if session_id.trim().is_empty() || self.bg.is_session_closed(session_id) {
            return None;
        }
        run_blocking_io(|| {
            let dir = ensure_runtime_subdir(&self.data_dir, Some("bg-tokens")).ok()?;
            let mut state = crate::util::lock_unpoisoned(&self.tokens);
            if state.closed
                || state.revoked_sessions.contains(session_id)
                || self.bg.is_session_closed(session_id)
            {
                return None;
            }
            state.book.ensure(session_id, &dir, "", cwd)
        })
    }

    fn resolve_session(&self, token: &str) -> Option<(String, PathBuf)> {
        let state = crate::util::lock_unpoisoned(&self.tokens);
        if state.closed {
            return None;
        }
        let (sid, cwd) = state.book.resolve(token)?;
        if state.revoked_sessions.contains(sid) {
            return None;
        }
        Some((sid.to_owned(), cwd.clone()))
    }

    async fn run_idempotent<T, F, Fut>(
        &self,
        sid: &str,
        args: &Value,
        fingerprint: &str,
        attach_wake_hint: bool,
        exec: F,
    ) -> Result<String, String>
    where
        T: serde::Serialize,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, String>>,
    {
        let guard = match optional_req_id(args)? {
            Some(id) => match self.dedup.reserve(sid, id, fingerprint).await? {
                ReserveOutcome::Acquired(g) => Some(g),
                ReserveOutcome::Deduplicated(cached) => {
                    return serde_json::to_string_pretty(&cached).map_err(|e| e.to_string());
                }
            },
            None => None,
        };
        let info = exec().await?;
        let raw = serde_json::to_value(&info).map_err(|e| e.to_string())?;
        let payload = if attach_wake_hint {
            with_next_hint(raw)
        } else {
            raw
        };
        if let Some(g) = guard {
            g.complete(payload.clone());
        }
        serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
    }

    async fn call_tool(
        &self,
        sid: &str,
        cwd: PathBuf,
        tool: &str,
        args: &Value,
    ) -> Result<String, String> {
        if self.bg.is_session_closed(sid) {
            return Err("会话已归档，后台任务工具已禁用".into());
        }
        let arg_trimmed = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("").trim();
        match tool {
            "mesh_bg_run" => {
                let cmd = required_str(args, "command")?;
                let name = optional_str(args, "name")?;
                let notify = optional_bool(args, "notify_on_finish")?.unwrap_or(true);
                let fp = bg_tool_fingerprint(
                    tool,
                    &json!([
                        &cmd,
                        name.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                        notify,
                    ]),
                );
                self.run_idempotent(sid, args, &fp, notify, || async move {
                    self.bg
                        .spawn_command(sid, cwd, name, cmd, notify)
                        .await
                        .map_err(|e| e.to_string())
                })
                .await
            }
            "mesh_bg_timer" => {
                let delay_secs = args
                    .get("delay_secs")
                    .and_then(Value::as_u64)
                    .filter(|&n| (1..=86_400).contains(&n))
                    .ok_or_else(|| "参数 delay_secs 必须为 1..=86400 的整数".to_owned())?;
                let prompt = required_str(args, "prompt")?;
                let name = optional_str(args, "name")?;
                let fp = bg_tool_fingerprint(
                    tool,
                    &json!([
                        delay_secs,
                        &prompt,
                        name.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                    ]),
                );
                self.run_idempotent(sid, args, &fp, true, || async move {
                    self.bg
                        .schedule_timer(sid, name, delay_secs, prompt)
                        .await
                        .map_err(|e| e.to_string())
                })
                .await
            }
            "mesh_bg_list" => {
                let tasks = self.bg.list(sid).await;
                serde_json::to_string_pretty(&json!({ "tasks": tasks })).map_err(|e| e.to_string())
            }
            "mesh_bg_logs" => {
                let task_id = arg_trimmed("task_id");
                let tail_chars = optional_positive_usize(args, "tail_chars")?.unwrap_or(8_000);
                let max_bytes = optional_positive_usize(args, "max_bytes")?
                    .map(|n| n.min(DEFAULT_MCP_OUTPUT_MAX_BYTES))
                    .unwrap_or(DEFAULT_MCP_OUTPUT_MAX_BYTES);
                let (info, raw_log, char_truncated) = self
                    .bg
                    .read_log_as_agent(sid, task_id, tail_chars)
                    .await
                    .map_err(|e| e.to_string())?;
                // 按 JSON 转义后字节数截断尾部，避免 ANSI 控制符（\u001b）经 JSON 转义 6 倍膨胀击穿 24 KiB 上限。
                let (log, byte_truncated) = truncate_json_escaped_tail(&raw_log, max_bytes);
                serde_json::to_string_pretty(&json!({
                    "task_id": task_id,
                    "status": info.status,
                    "exit_code": info.exit_code,
                    "truncated": char_truncated || byte_truncated,
                    "log": log,
                }))
                .map_err(|e| e.to_string())
            }
            "mesh_bg_stop" => {
                let task_id = arg_trimmed("task_id");
                let info = self
                    .bg
                    .stop(sid, task_id)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_string_pretty(&info).map_err(|e| e.to_string())
            }
            _ => Err(format!("未知后台任务工具: {tool}")),
        }
    }
}

impl Drop for BgMcpServer {
    fn drop(&mut self) {
        self.shutdown.notify_waiters();
        self.cleanup_all_tokens();
    }
}

/// 运行 `mesh-server bg-mcp` 标准 stdio MCP 桥接循环。
pub async fn run_bg_mcp(addr: &str, token: &str) -> Result<(), String> {
    run_stdio_mcp_bridge(
        addr,
        token,
        StdioBridgeConfig {
            server_name: BG_MCP_NAME,
            instructions: BG_MCP_INSTRUCTIONS,
            tools: tool_definitions(),
            timeout: RPC_TIMEOUT,
            service_label: "后台任务",
        },
    )
    .await
}

/// 多线程 Tokio 运行时下使用 `block_in_place` 隔离同步文件落盘，避免阻塞异步工作线程。
fn run_blocking_io<T>(op: impl FnOnce() -> T) -> T {
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|rt| rt.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(op)
    } else {
        op()
    }
}

fn required_str(args: &Value, key: &str) -> Result<String, String> {
    let Some(val) = args.get(key) else {
        return Err(format!("缺少必填参数 {key}"));
    };
    let Some(s) = val.as_str() else {
        return Err(format!("参数 {key} 必须是字符串"));
    };
    Ok(s.trim().to_owned())
}

fn optional_str(args: &Value, key: &str) -> Result<Option<String>, String> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(s) = val.as_str() else {
        return Err(format!("参数 {key} 必须是字符串"));
    };
    Ok(Some(s.to_owned()))
}

fn optional_bool(args: &Value, key: &str) -> Result<Option<bool>, String> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(b) = val.as_bool() else {
        return Err(format!("参数 {key} 必须是布尔值"));
    };
    Ok(Some(b))
}

fn optional_req_id(args: &Value) -> Result<Option<&str>, String> {
    let Some(val) = args.get("client_request_id") else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(raw) = val.as_str() else {
        return Err("client_request_id 必须是字符串".to_owned());
    };
    validate_request_id(Some(raw))
}

fn optional_positive_usize(args: &Value, key: &str) -> Result<Option<usize>, String> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(n) = val.as_u64().filter(|&n| n >= 1) else {
        return Err(format!("参数 {key} 必须为 >= 1 的正整数"));
    };
    Ok(Some(usize::try_from(n).unwrap_or(usize::MAX)))
}

/// 零堆分配计算单个 Unicode 字符在 JSON 字符串字面量中转义后的字节长度。
const fn json_char_escaped_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\x08' | '\x0c' | '\n' | '\r' | '\t' => 2,
        '\x00'..='\x1f' => 6, // \u00XX
        _ => ch.len_utf8(),
    }
}

/// 按 JSON 字符串转义后的字节上限保留尾部（不计外层双引号），杜绝控制字符 6x 膨胀击穿 `max_bytes` 且零临时分配。
fn truncate_json_escaped_tail(text: &str, max_bytes: usize) -> (String, bool) {
    let mut kept = 0usize;
    let mut start = text.len();
    for (idx, ch) in text.char_indices().rev() {
        let cost = json_char_escaped_len(ch);
        if kept.saturating_add(cost) > max_bytes {
            return (text[start..].to_owned(), true);
        }
        kept = kept.saturating_add(cost);
        start = idx;
    }
    (text.to_owned(), false)
}

fn bg_tool_fingerprint(tool: &str, key_params: &Value) -> String {
    let payload = serde_json::to_vec(&json!([tool, key_params])).unwrap_or_default();
    crate::util::sha256_hex(&payload)
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "mesh_bg_run",
            "description": "Run a long-lived shell command (build, test, dev server, monitor) managed by MeshAgent Hub and return task_id immediately. Visible in the Tasks panel; wakes this session with exit code and tail output on finish.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command to run in background." },
                    "name": { "type": "string", "description": "Short task label shown in the Tasks panel." },
                    "notify_on_finish": { "type": "boolean", "description": "Wake this session automatically when finished (default true)." },
                    "client_request_id": { "type": "string", "description": "Optional idempotency key deduplicated for 5 minutes." }
                },
                "required": ["command"]
            }
        },
        {
            "name": "mesh_bg_timer",
            "description": "Schedule a one-shot wakeup timer (1-86400s) for delayed CI, deploy, or status checks instead of shell sleep. End your turn after scheduling; Hub wakes this session when due.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "delay_secs": { "type": "integer", "minimum": 1, "maximum": 86400, "description": "Delay in seconds." },
                    "prompt": { "type": "string", "description": "Wakeup instruction delivered when the timer fires." },
                    "name": { "type": "string", "description": "Short timer label shown in the Tasks panel." },
                    "client_request_id": { "type": "string", "description": "Optional idempotency key deduplicated for 5 minutes." }
                },
                "required": ["delay_secs", "prompt"]
            }
        },
        {
            "name": "mesh_bg_list",
            "description": "List Hub-managed background tasks and timers for this session (running and recent).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "mesh_bg_logs",
            "description": "Read live or trailing log output of a managed background task.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Background task id." },
                    "tail_chars": { "type": "integer", "description": "Trailing character count (default 8000)." },
                    "max_bytes": { "type": "integer", "minimum": 1, "description": "Optional UTF-8 byte cap (default and max 24576)." }
                },
                "required": ["task_id"]
            }
        },
        {
            "name": "mesh_bg_stop",
            "description": "Stop a running managed background command or cancel a pending timer.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Background task or timer id." }
                },
                "required": ["task_id"]
            }
        }
    ])
}

#[cfg(test)]
#[path = "bg_mcp_tests.rs"]
mod tests;
