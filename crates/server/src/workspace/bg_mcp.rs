//! `mesh_bg` 内置后台任务 MCP 桥接与环回 RPC 服务（跨 4 家 CLI 通用，零外部重进程）。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mesh_protocol::ExternalMcpServer;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use crate::workspace::bg_tasks::BackgroundTaskManager;
use crate::workspace::bg_tasks::guard::{
    DEFAULT_MCP_OUTPUT_MAX_BYTES, IdempotencyCache, truncate_utf8_tail, validate_request_id,
    with_next_hint,
};
use crate::workspace::loopback_mcp::{
    BridgeResponse, StdioBridgeConfig, TokenBook, run_stdio_mcp_bridge, serve_loopback_rpc,
    sweep_orphan_tokens,
};
use crate::workspace::private_fs::ensure_runtime_subdir;

/// 内置后台任务 MCP 保留名称。
pub const BG_MCP_NAME: &str = "mesh_bg";

const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const BG_MCP_INSTRUCTIONS: &str = "MeshAgent Hub-managed background tasks and timers. Prefer mesh_bg_run for long builds, tests, or dev servers, and mesh_bg_timer for delayed checks instead of shell sleep. Tasks appear in the Tasks panel and automatically wake this session on completion.";

/// 仅对只读查询、定时唤醒与停止取消免审；`mesh_bg_run` 执行 Shell 命令，在 Ask 模式下照常弹审批卡。
pub fn is_safe_bg_tool(tool_name: &str) -> bool {
    let low = tool_name.trim().to_ascii_lowercase();
    let short = low
        .strip_prefix("mcp__mesh_bg__")
        .or_else(|| low.strip_prefix("mesh_bg:"))
        .or_else(|| low.strip_prefix("mesh_bg/"))
        .or_else(|| low.strip_prefix("mesh_bg."))
        .unwrap_or(&low);
    matches!(
        short,
        "mesh_bg_list" | "mesh_bg_logs" | "mesh_bg_timer" | "mesh_bg_stop"
    )
}

/// Hub 侧环回 RPC 服务，承载各会话 `mesh-server bg-mcp` 桥接调用。
pub struct BgMcpServer {
    bg: Arc<BackgroundTaskManager>,
    data_dir: PathBuf,
    rpc_addr: SocketAddr,
    /// 会话令牌簿，元数据为该会话当前工作目录。
    tokens: StdMutex<TokenBook<PathBuf>>,
    /// 异步写工具短期幂等去重缓存（5 分钟 LRU，支持并发占位与总字节上限）。
    dedup: IdempotencyCache,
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
        // 令牌只存在于内存：启动时清掉上次崩溃遗留的凭据文件，再预注册停机通知。
        if let Ok(dir) = ensure_runtime_subdir(&data_dir, Some("bg-tokens")) {
            tokio::task::spawn_blocking(move || sweep_orphan_tokens(&dir, ""))
                .await
                .map_err(|err| format!("清扫后台任务遗留令牌失败: {err}"))?;
        }
        let mut stopping = bg.subscribe_shutdown();
        let stop = async move {
            let _ = stopping.wait_for(|&stopped| stopped).await;
        };
        let server = Arc::new(Self {
            bg,
            data_dir,
            rpc_addr,
            tokens: StdMutex::new(TokenBook::default()),
            dedup: IdempotencyCache::default(),
        });
        let srv = Arc::clone(&server);
        tokio::spawn(async move {
            let handler = {
                let srv = Arc::clone(&srv);
                Arc::new(move |req: crate::workspace::loopback_mcp::BridgeRequest| {
                    let srv = Arc::clone(&srv);
                    async move {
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
            srv.cleanup_all_tokens();
        });
        Ok(server)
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

    /// 吊销并回收指定会话的私有令牌文件与幂等缓存（供会话归档清理调用）。
    pub fn revoke_session(&self, session_id: &str) {
        self.tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .revoke(session_id);
        self.dedup.remove_session(session_id);
    }

    /// 停机或析构时回收全部由本实例签发的私有令牌文件与幂等缓存。
    pub fn cleanup_all_tokens(&self) {
        self.tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .revoke_all();
        self.dedup.clear();
    }

    fn ensure_cred(&self, session_id: &str, cwd: PathBuf) -> Option<PathBuf> {
        if session_id.trim().is_empty() {
            return None;
        }
        let dir = ensure_runtime_subdir(&self.data_dir, Some("bg-tokens")).ok()?;
        self.tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ensure(session_id, &dir, "", cwd)
    }

    fn resolve_session(&self, token: &str) -> Option<(String, PathBuf)> {
        let book = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        book.resolve(token)
            .map(|(sid, cwd)| (sid.to_owned(), cwd.clone()))
    }

    async fn call_tool(
        &self,
        sid: &str,
        cwd: PathBuf,
        tool: &str,
        args: &Value,
    ) -> Result<String, String> {
        match tool {
            "mesh_bg_run" => {
                let req_id = optional_req_id(args)?;
                let guard = match req_id {
                    Some(id) => match self.dedup.reserve(sid, tool, id).await {
                        Ok(g) => Some(g),
                        Err(cached) => {
                            return serde_json::to_string_pretty(&cached)
                                .map_err(|e| e.to_string());
                        }
                    },
                    None => None,
                };
                let cmd = args
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let name = args.get("name").and_then(Value::as_str).map(str::to_owned);
                let notify = args
                    .get("notify_on_finish")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let info = self
                    .bg
                    .spawn_command(sid, cwd, name, cmd, notify)
                    .await
                    .map_err(|e| e.to_string())?;
                let payload =
                    with_next_hint(serde_json::to_value(&info).map_err(|e| e.to_string())?);
                if let Some(g) = guard {
                    g.complete(payload.clone());
                }
                serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
            }
            "mesh_bg_timer" => {
                let req_id = optional_req_id(args)?;
                let guard = match req_id {
                    Some(id) => match self.dedup.reserve(sid, tool, id).await {
                        Ok(g) => Some(g),
                        Err(cached) => {
                            return serde_json::to_string_pretty(&cached)
                                .map_err(|e| e.to_string());
                        }
                    },
                    None => None,
                };
                let delay_secs = args
                    .get("delay_secs")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| "缺少正整数参数 delay_secs".to_owned())?;
                let prompt = args
                    .get("prompt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let name = args.get("name").and_then(Value::as_str).map(str::to_owned);
                let info = self
                    .bg
                    .schedule_timer(sid, name, delay_secs, prompt)
                    .await
                    .map_err(|e| e.to_string())?;
                let payload =
                    with_next_hint(serde_json::to_value(&info).map_err(|e| e.to_string())?);
                if let Some(g) = guard {
                    g.complete(payload.clone());
                }
                serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
            }
            "mesh_bg_list" => {
                let tasks = self.bg.list(sid).await;
                serde_json::to_string_pretty(&json!({ "tasks": tasks })).map_err(|e| e.to_string())
            }
            "mesh_bg_logs" => {
                let task_id = args
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let tail_chars = args
                    .get("tail_chars")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(8_000);
                let max_bytes = args
                    .get("max_bytes")
                    .and_then(Value::as_u64)
                    .map(|n| (n as usize).clamp(1, DEFAULT_MCP_OUTPUT_MAX_BYTES))
                    .unwrap_or(DEFAULT_MCP_OUTPUT_MAX_BYTES);
                let (raw_log, char_truncated) = self
                    .bg
                    .read_log(sid, task_id, tail_chars)
                    .await
                    .map_err(|e| e.to_string())?;
                let (log, byte_truncated) = truncate_utf8_tail(&raw_log, max_bytes);
                serde_json::to_string_pretty(&json!({
                    "task_id": task_id,
                    "truncated": char_truncated || byte_truncated,
                    "log": log,
                }))
                .map_err(|e| e.to_string())
            }
            "mesh_bg_stop" => {
                let task_id = args
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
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

    /// 惰性返回停机通知适配器（仅在外部测试/兼容调用时按需创建，不在 `start` 时空跑转发协程）。
    pub fn shutdown_handle(&self) -> Arc<Notify> {
        self.bg.shutdown_handle()
    }
}

impl Drop for BgMcpServer {
    fn drop(&mut self) {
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

fn optional_req_id(args: &Value) -> Result<Option<&str>, String> {
    validate_request_id(args.get("client_request_id").and_then(Value::as_str))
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
mod tests {
    use super::*;
    use crate::workspace::loopback_mcp::{forward_tool_call, initialize_result};
    use tokio::sync::broadcast;
    use uuid::Uuid;

    #[test]
    fn safe_bg_tool_whitelist_never_auto_approves_shell_run() {
        assert!(is_safe_bg_tool("mesh_bg_list"));
        assert!(is_safe_bg_tool("mcp__mesh_bg__mesh_bg_timer"));
        assert!(is_safe_bg_tool("mesh_bg:mesh_bg_logs"));
        assert!(is_safe_bg_tool("mesh_bg.mesh_bg_list"));
        assert!(is_safe_bg_tool("mesh_bg/mesh_bg_stop"));
        assert!(!is_safe_bg_tool("mesh_bg_run"));
        assert!(!is_safe_bg_tool("mcp__mesh_bg__mesh_bg_run"));
        assert!(!is_safe_bg_tool("mesh_bg.mesh_bg_run"));
    }

    #[test]
    fn initialize_result_includes_standard_instructions() {
        let res = initialize_result(BG_MCP_NAME, BG_MCP_INSTRUCTIONS);
        let inst = res["instructions"].as_str().unwrap_or("");
        assert!(inst.contains("mesh_bg_run"));
        assert!(inst.contains("mesh_bg_timer"));
        let tools = tool_definitions().to_string();
        assert!(tools.contains("Tasks panel"));
        assert!(!tools.contains("进程"));
    }

    #[tokio::test]
    async fn token_lives_under_runtime_with_strict_perms_and_cleans_up_on_revoke_and_shutdown()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!("mesh-bg-mcp-{}", Uuid::new_v4()));
        let (tx, _) = broadcast::channel(8);
        let bg = BackgroundTaskManager::new(tx, dir.clone());
        let srv = BgMcpServer::start(bg, dir.clone()).await?;

        let token_a = srv
            .ensure_cred("sess-a", dir.clone())
            .ok_or("签发令牌 A 失败")?;
        let token_b = srv
            .ensure_cred("sess-b", dir.clone())
            .ok_or("签发令牌 B 失败")?;
        assert!(token_a.starts_with(dir.join("runtime/bg-tokens")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&token_a)
                .map_err(|e| e.to_string())?
                .permissions()
                .mode()
                & 0o777;
            let dir_mode = std::fs::metadata(dir.join("runtime/bg-tokens"))
                .map_err(|e| e.to_string())?
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
            assert_eq!(dir_mode, 0o700);
        }

        let raw_a = std::fs::read_to_string(&token_a).map_err(|e| e.to_string())?;
        let bad = forward_tool_call(
            srv.rpc_addr,
            "wrong-token",
            "mesh_bg_list".into(),
            json!({}),
            Duration::from_secs(2),
            "后台任务",
        )
        .await;
        assert!(!bad.ok);
        let ok = forward_tool_call(
            srv.rpc_addr,
            &raw_a,
            "mesh_bg_list".into(),
            json!({}),
            Duration::from_secs(2),
            "后台任务",
        )
        .await;
        assert!(ok.ok);

        srv.revoke_session("sess-a");
        assert!(!token_a.exists());
        let revoked = forward_tool_call(
            srv.rpc_addr,
            &raw_a,
            "mesh_bg_list".into(),
            json!({}),
            Duration::from_secs(2),
            "后台任务",
        )
        .await;
        assert!(!revoked.ok);

        srv.shutdown_handle().notify_waiters();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while token_b.exists() && tokio::time::Instant::now() < deadline {
            tokio::task::yield_now().await;
        }
        assert!(!token_b.exists(), "停机后必须清理剩余令牌文件");

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn timer_returns_next_hint_deduplicates_and_logs_cap_utf8_bytes() -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!("mesh-bg-guard-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| e.to_string())?;
        let (tx, _) = broadcast::channel(8);
        let bg = BackgroundTaskManager::new(tx, dir.clone());
        let srv = BgMcpServer::start(Arc::clone(&bg), dir.clone()).await?;

        let timer_args = json!({
            "delay_secs": 300,
            "prompt": "稍后检查",
            "client_request_id": "tmr-req-1",
        });
        let first: Value = serde_json::from_str(
            &srv.call_tool("sess-1", dir.clone(), "mesh_bg_timer", &timer_args)
                .await?,
        )
        .map_err(|e| e.to_string())?;
        let task_id = first["id"].as_str().ok_or("缺少 id")?.to_owned();
        assert!(
            first["next"]
                .as_str()
                .is_some_and(|s| s.contains("Do not poll")),
            "mesh_bg_timer 应附带防轮询 next 指令"
        );

        let dup: Value = serde_json::from_str(
            &srv.call_tool("sess-1", dir.clone(), "mesh_bg_timer", &timer_args)
                .await?,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(dup["id"], task_id);
        assert_eq!(dup["deduplicated"], true);
        assert_eq!(bg.list("sess-1").await.len(), 1);

        // 直接写入中文日志验证 mesh_bg_logs 的 UTF-8 字节末尾截断（零外部进程）。
        bg.append_log_for_test("sess-1", &task_id, &"你好世界".repeat(10))
            .await?;
        let logs: Value = serde_json::from_str(
            &srv.call_tool(
                "sess-1",
                dir.clone(),
                "mesh_bg_logs",
                &json!({ "task_id": task_id, "max_bytes": 14 }),
            )
            .await?,
        )
        .map_err(|e| e.to_string())?;
        let log_text = logs["log"].as_str().ok_or("缺少 log")?;
        assert!(log_text.len() <= 14);
        assert_eq!(logs["truncated"], true);

        srv.shutdown_handle().notify_waiters();
        let _ = bg.stop("sess-1", &task_id).await;
        bg.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
