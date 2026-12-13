//! `mesh_bg` 内置后台任务 MCP 桥接与环回 RPC 服务（跨 4 家 CLI 通用，零外部重进程）。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mesh_protocol::ExternalMcpServer;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore, mpsc};
use uuid::Uuid;

use crate::workspace::bg_tasks::BackgroundTaskManager;

/// 内置后台任务 MCP 保留名称。
pub const BG_MCP_NAME: &str = "mesh_bg";

const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_CONNS: usize = 64;

/// 仅对只读查询、定时唤醒与停止取消免审；`mesh_bg_run` 执行 Shell 命令，在 Ask 模式下照常弹审批卡。
pub fn is_safe_bg_tool(tool_name: &str) -> bool {
    let low = tool_name.trim().to_ascii_lowercase();
    let short = low
        .strip_prefix("mcp__mesh_bg__")
        .or_else(|| low.strip_prefix("mesh_bg:"))
        .or_else(|| low.strip_prefix("mesh_bg/"))
        .unwrap_or(&low);
    matches!(
        short,
        "mesh_bg_list" | "mesh_bg_logs" | "mesh_bg_timer" | "mesh_bg_stop"
    )
}

#[derive(Debug, Serialize, Deserialize)]
struct BgBridgeReq {
    token: String,
    tool: String,
    #[serde(default)]
    arguments: Value,
}

#[derive(Debug, Serialize, Deserialize)]
struct BgBridgeResp {
    ok: bool,
    text: String,
}

struct SessionCred {
    token: String,
    token_path: PathBuf,
    cwd: PathBuf,
}

/// Hub 侧环回 RPC 服务，承载各会话 `mesh-server bg-mcp` 桥接调用。
pub struct BgMcpServer {
    bg: Arc<BackgroundTaskManager>,
    data_dir: PathBuf,
    rpc_addr: SocketAddr,
    creds: StdMutex<HashMap<String, SessionCred>>,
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
        let shutdown = bg.shutdown_handle();
        let server = Arc::new(Self {
            bg,
            data_dir,
            rpc_addr,
            creds: StdMutex::new(HashMap::new()),
            shutdown: Arc::clone(&shutdown),
        });
        let srv = Arc::clone(&server);
        tokio::spawn(async move {
            serve_loopback(listener, srv, shutdown).await;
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

    fn ensure_cred(&self, session_id: &str, cwd: PathBuf) -> Option<PathBuf> {
        let mut map = self.creds.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get_mut(session_id) {
            existing.cwd = cwd.clone();
            if existing.token_path.exists() {
                return Some(existing.token_path.clone());
            }
        }
        let dir = self.data_dir.join("bg-tokens");
        std::fs::create_dir_all(&dir).ok()?;
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let safe_id: String = session_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let path = dir.join(format!("{safe_id}.token"));
        write_private_token(&path, &token).ok()?;
        map.insert(
            session_id.to_owned(),
            SessionCred {
                token,
                token_path: path.clone(),
                cwd,
            },
        );
        Some(path)
    }

    fn resolve_session(&self, token: &str) -> Option<(String, PathBuf)> {
        if token.is_empty() {
            return None;
        }
        let map = self.creds.lock().unwrap_or_else(|e| e.into_inner());
        map.iter()
            .find(|(_, cred)| cred.token == token)
            .map(|(sid, cred)| (sid.clone(), cred.cwd.clone()))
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
                serde_json::to_string_pretty(&info).map_err(|e| e.to_string())
            }
            "mesh_bg_timer" => {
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
                serde_json::to_string_pretty(&info).map_err(|e| e.to_string())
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
                let (log, truncated) = self
                    .bg
                    .read_log(sid, task_id, tail_chars)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_string_pretty(&json!({
                    "task_id": task_id,
                    "truncated": truncated,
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

    pub fn shutdown_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.shutdown)
    }
}

fn write_private_token(path: &PathBuf, token: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(token.as_bytes())?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, token)
    }
}

async fn serve_loopback(listener: TcpListener, srv: Arc<BgMcpServer>, shutdown: Arc<Notify>) {
    let limiter = Arc::new(Semaphore::new(MAX_CONNS));
    loop {
        let accepted = tokio::select! {
            _ = shutdown.notified() => break,
            res = listener.accept() => res,
        };
        let Ok((stream, _)) = accepted else {
            continue;
        };
        let Ok(permit) = Arc::clone(&limiter).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let srv = Arc::clone(&srv);
        tokio::spawn(async move {
            let _permit = permit;
            let _ = tokio::time::timeout(RPC_TIMEOUT, handle_conn(stream, srv)).await;
        });
    }
}

async fn handle_conn(stream: TcpStream, srv: Arc<BgMcpServer>) {
    let (reader, mut writer) = stream.into_split();
    let mut limited = BufReader::new(reader.take((MAX_LINE_BYTES + 1) as u64));
    let mut line = String::new();
    match limited.read_line(&mut line).await {
        Ok(0) | Err(_) => return,
        Ok(n) if n > MAX_LINE_BYTES => {
            let _ = write_resp(
                &mut writer,
                BgBridgeResp {
                    ok: false,
                    text: "请求超出上限".into(),
                },
            )
            .await;
            return;
        }
        Ok(_) => {}
    }
    let resp = match serde_json::from_str::<BgBridgeReq>(&line) {
        Ok(req) => match srv.resolve_session(&req.token) {
            Some((sid, cwd)) => match srv.call_tool(&sid, cwd, &req.tool, &req.arguments).await {
                Ok(text) => BgBridgeResp { ok: true, text },
                Err(text) => BgBridgeResp { ok: false, text },
            },
            None => BgBridgeResp {
                ok: false,
                text: "后台任务鉴权失败或令牌已失效".into(),
            },
        },
        Err(err) => BgBridgeResp {
            ok: false,
            text: format!("请求解析失败: {err}"),
        },
    };
    let _ = write_resp(&mut writer, resp).await;
}

async fn write_resp(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    resp: BgBridgeResp,
) -> std::io::Result<()> {
    let Ok(mut raw) = serde_json::to_string(&resp) else {
        return Ok(());
    };
    raw.push('\n');
    writer.write_all(raw.as_bytes()).await?;
    writer.flush().await
}

/// 运行 `mesh-server bg-mcp` 标准 stdio MCP 桥接循环。
pub async fn run_bg_mcp(addr: &str, token: &str) -> Result<(), String> {
    let loopback: SocketAddr = addr
        .parse()
        .map_err(|err| format!("无效的环回地址 {addr}: {err}"))?;
    if !loopback.ip().is_loopback() {
        return Err(format!("安全策略拒绝非本机环回地址: {addr}"));
    }

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let (out_tx, mut out_rx) = mpsc::channel::<Value>(64);
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(reply) = out_rx.recv().await {
            let Ok(mut encoded) = serde_json::to_string(&reply) else {
                continue;
            };
            encoded.push('\n');
            if stdout.write_all(encoded.as_bytes()).await.is_err() {
                break;
            }
            if stdout.flush().await.is_err() {
                break;
            }
        }
    });

    let token = Arc::new(token.to_owned());
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|err| format!("读取 MCP stdin 失败: {err}"))?
    {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(id) = msg.get("id").filter(|v| !v.is_null()).cloned() else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        match method {
            "initialize" => {
                let _ = out_tx
                    .send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": initialize_result()
                    }))
                    .await;
            }
            "ping" => {
                let _ = out_tx
                    .send(json!({ "jsonrpc": "2.0", "id": id, "result": {} }))
                    .await;
            }
            "tools/list" => {
                let _ = out_tx
                    .send(json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": tool_definitions() } }))
                    .await;
            }
            "tools/call" => {
                let tool = msg
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let arguments = msg
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let tx = out_tx.clone();
                let tok = Arc::clone(&token);
                tokio::spawn(async move {
                    let resp = forward_call(loopback, &tok, &tool, arguments).await;
                    let _ = tx
                        .send(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": resp.text }],
                                "isError": !resp.ok
                            }
                        }))
                        .await;
                });
            }
            _ => {
                let _ = out_tx
                    .send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": format!("Method not found: {method}") }
                    }))
                    .await;
            }
        }
    }
    drop(out_tx);
    let _ = writer.await;
    Ok(())
}

async fn forward_call(addr: SocketAddr, token: &str, tool: &str, arguments: Value) -> BgBridgeResp {
    let task = async {
        let mut stream = TcpStream::connect(addr)
            .await
            .map_err(|e| format!("连接 Hub 后台任务服务失败: {e}"))?;
        let mut raw = serde_json::to_string(&BgBridgeReq {
            token: token.to_owned(),
            tool: tool.to_owned(),
            arguments,
        })
        .map_err(|e| e.to_string())?;
        raw.push('\n');
        stream
            .write_all(raw.as_bytes())
            .await
            .map_err(|e| format!("发送请求失败: {e}"))?;
        stream.flush().await.map_err(|e| e.to_string())?;

        let mut reader = BufReader::new(stream.take((MAX_LINE_BYTES + 1) as u64));
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("读取响应失败: {e}"))?;
        serde_json::from_str::<BgBridgeResp>(&line).map_err(|e| format!("解析响应失败: {e}"))
    };
    match tokio::time::timeout(RPC_TIMEOUT, task).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(text)) => BgBridgeResp { ok: false, text },
        Err(_) => BgBridgeResp {
            ok: false,
            text: "调用 Hub 后台任务超时".into(),
        },
    }
}

const BG_MCP_INSTRUCTIONS: &str = "MeshAgent Hub-managed background tasks and timers. Prefer mesh_bg_run for long builds, tests, or dev servers, and mesh_bg_timer for delayed checks instead of shell sleep. Tasks appear in the Tasks panel and automatically wake this session on completion.";

fn initialize_result() -> Value {
    json!({
        "protocolVersion": "2024-11-05",
        "capabilities": { "tools": {} },
        "serverInfo": {
            "name": BG_MCP_NAME,
            "version": env!("CARGO_PKG_VERSION")
        },
        "instructions": BG_MCP_INSTRUCTIONS
    })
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
                    "notify_on_finish": { "type": "boolean", "description": "Wake this session automatically when finished (default true)." }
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
                    "name": { "type": "string", "description": "Short timer label shown in the Tasks panel." }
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
                    "tail_chars": { "type": "integer", "description": "Trailing character count (default 8000)." }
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
    use super::{initialize_result, is_safe_bg_tool, tool_definitions};

    #[test]
    fn safe_bg_tool_whitelist_never_auto_approves_shell_run() {
        assert!(is_safe_bg_tool("mesh_bg_list"));
        assert!(is_safe_bg_tool("mcp__mesh_bg__mesh_bg_timer"));
        assert!(is_safe_bg_tool("mesh_bg:mesh_bg_logs"));
        assert!(is_safe_bg_tool("mesh_bg_stop"));
        assert!(!is_safe_bg_tool("mesh_bg_run"));
        assert!(!is_safe_bg_tool("mcp__mesh_bg__mesh_bg_run"));
    }

    #[test]
    fn initialize_result_includes_standard_instructions() {
        let res = initialize_result();
        let inst = res["instructions"].as_str().unwrap_or("");
        assert!(inst.contains("mesh_bg_run"));
        assert!(inst.contains("mesh_bg_timer"));
        let tools = tool_definitions().to_string();
        assert!(tools.contains("Tasks panel"));
        assert!(!tools.contains("进程"));
    }
}
