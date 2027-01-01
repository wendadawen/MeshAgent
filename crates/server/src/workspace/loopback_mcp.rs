//! 通用本机环回 MCP 宿主与标准 stdio 桥接底座。
//!
//! 统一提供并发限流 NDJSON 环回短连接服务、标准 JSON-RPC 2.0 stdio MCP 桥接循环、
//! 以及常量时间令牌校验原语，供 `workspace::bg_mcp` 与上层 `team` 直接复用。

use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};
use tracing::{debug, warn};

#[path = "loopback_mcp_support.rs"]
mod support;
pub use self::support::TokenBook;
use self::support::{
    BoundedLineError, LoopbackQuota, MAX_CONCURRENT_CONNS, StdioAction, jsonrpc_err, jsonrpc_ok,
    parse_stdio_message, read_bounded_utf8_line, read_stdio_bounded_line, remove_token_file,
};

const MAX_REQ_BYTES: usize = 2 * 1024 * 1024;
const MAX_RESP_BYTES: usize = 4 * 1024 * 1024;
const READ_REQ_TIMEOUT: Duration = Duration::from_secs(2);
const WRITE_RESP_TIMEOUT: Duration = Duration::from_secs(2);
const CLIENT_TIMEOUT_SLACK: Duration = Duration::from_secs(5);
/// 工具响应超时后仍保留后台执行与并发许可的最大宽限上限，到期强制中止并回收许可防永久饿死。
const EXEC_ABORT_GRACE: Duration = Duration::from_secs(15);

/// 桥接子进程发往 Hub 环回服务的单次工具调用请求。
#[derive(Debug, Serialize, Deserialize)]
pub struct BridgeRequest {
    pub token: String,
    pub tool: String,
    #[serde(default)]
    pub arguments: Value,
}

/// Hub 环回服务返回给桥接子进程的调用结果。
#[derive(Debug, Serialize, Deserialize)]
pub struct BridgeResponse {
    pub ok: bool,
    pub text: String,
}

/// 仅在响应写回成功后提交读取回执。超时或断连直接丢弃未执行的确认。
pub(crate) struct BridgeReply {
    pub response: BridgeResponse,
    pub delivered: Option<futures_util::future::BoxFuture<'static, ()>>,
}
impl From<BridgeResponse> for BridgeReply {
    fn from(response: BridgeResponse) -> Self {
        Self {
            response,
            delivered: None,
        }
    }
}
impl BridgeResponse {
    fn err(text: impl Into<String>) -> Self {
        Self {
            ok: false,
            text: text.into(),
        }
    }
}

/// stdio MCP 桥接进程静态元信息配置。
pub struct StdioBridgeConfig {
    pub server_name: &'static str,
    pub instructions: &'static str,
    pub tools: Value,
    pub timeout: Duration,
    pub service_label: &'static str,
}

/// 在派生服务协程**之前**预注册停机通知：之后任意时刻的 `notify_waiters` 都不会丢失。
pub fn arm_shutdown(notify: &Arc<Notify>) -> impl Future<Output = ()> + Send + Unpin + 'static {
    let mut fut = Box::pin(Arc::clone(notify).notified_owned());
    fut.as_mut().enable();
    fut
}

/// 启动时清扫上次崩溃遗留的运行时普通文件（按前缀与后缀筛选，跳过软链）。
pub fn sweep_orphan_files(dir: &Path, prefix: &str, suffix: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(prefix) && name.ends_with(suffix) {
            remove_token_file(&entry.path());
        }
    }
}

/// 启动时清扫上次崩溃遗留的 `.token` 凭据文件。
pub fn sweep_orphan_tokens(dir: &Path, prefix: &str) {
    sweep_orphan_files(dir, prefix, ".token");
}

/// 通用停机感知、并发限流、50ms 瞬时错误退避的回环 `accept` 循环（供 RPC 与 CDP 代理复用）。
pub(crate) async fn run_bounded_accept<S, T, F, A>(
    shutdown: S,
    max_conns: usize,
    label: &str,
    mut accept: A,
    on_accept: impl Fn(T, OwnedSemaphorePermit),
) where
    S: Future<Output = ()>,
    F: Future<Output = std::io::Result<T>>,
    A: FnMut() -> F,
{
    let limiter = Arc::new(Semaphore::new(max_conns));
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            res = async { accept().await } => match res {
                Ok(conn) => {
                    if let Ok(permit) = Arc::clone(&limiter).try_acquire_owned() {
                        on_accept(conn, permit);
                    }
                }
                Err(err) => {
                    warn!("{label} accept 失败，50ms 后重试: {err}");
                    tokio::select! {
                        _ = &mut shutdown => break,
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    }
                }
            },
        }
    }
}

/// 启动本机环回 NDJSON 监听循环，实施全局/未鉴权/单会话分层并发配额、请求体积上限与超时许可回收。
/// `shutdown` 为循环外一次性预注册的停机信号（见 [`arm_shutdown`]），循环内不会再出现丢通知窗口。
pub async fn serve_loopback_rpc<F, Fut>(
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send,
    conn_timeout: Duration,
    handler: Arc<F>,
) where
    F: Fn(BridgeRequest) -> Fut + Send + Sync + 'static,
    Fut: Future + Send + 'static,
    Fut::Output: Into<BridgeReply> + Send + 'static,
{
    serve_loopback_rpc_with_quota(
        listener,
        shutdown,
        conn_timeout,
        EXEC_ABORT_GRACE,
        Arc::new(LoopbackQuota::default_limits()),
        handler,
    )
    .await;
}

async fn serve_loopback_rpc_with_quota<F, Fut>(
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send,
    conn_timeout: Duration,
    exec_abort_grace: Duration,
    quota: Arc<LoopbackQuota>,
    handler: Arc<F>,
) where
    F: Fn(BridgeRequest) -> Fut + Send + Sync + 'static,
    Fut: Future + Send + 'static,
    Fut::Output: Into<BridgeReply> + Send + 'static,
{
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            res = listener.accept() => match res {
                Ok((stream, _)) => {
                    let Some(permit) = quota.try_acquire_global() else {
                        tokio::spawn(async move {
                            let (_, mut writer) = stream.into_split();
                            write_resp(
                                &mut writer,
                                BridgeResponse::err("环回 MCP 服务繁忙，并发连接已达上限，请稍后重试"),
                            )
                            .await;
                        });
                        continue;
                    };
                    let handler = Arc::clone(&handler);
                    let q = Arc::clone(&quota);
                    tokio::spawn(async move {
                        handle_conn_with_quota(stream, conn_timeout, exec_abort_grace, handler, permit, q).await;
                    });
                }
                Err(err) => {
                    warn!("环回 RPC accept 失败，50ms 后重试: {err}");
                    tokio::select! {
                        _ = &mut shutdown => break,
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    }
                }
            },
        }
    }
}

#[cfg(test)]
async fn handle_conn<F, Fut>(
    stream: TcpStream,
    conn_timeout: Duration,
    handler: Arc<F>,
    permit: OwnedSemaphorePermit,
) where
    F: Fn(BridgeRequest) -> Fut + Send + Sync + 'static,
    Fut: Future + Send + 'static,
    Fut::Output: Into<BridgeReply> + Send + 'static,
{
    handle_conn_with_quota(
        stream,
        conn_timeout,
        EXEC_ABORT_GRACE,
        handler,
        permit,
        Arc::new(LoopbackQuota::default_limits()),
    )
    .await;
}

async fn handle_conn_with_quota<F, Fut>(
    stream: TcpStream,
    conn_timeout: Duration,
    exec_abort_grace: Duration,
    handler: Arc<F>,
    permit: OwnedSemaphorePermit,
    quota: Arc<LoopbackQuota>,
) where
    F: Fn(BridgeRequest) -> Fut + Send + Sync + 'static,
    Fut: Future + Send + 'static,
    Fut::Output: Into<BridgeReply> + Send + 'static,
{
    let deadline = tokio::time::Instant::now() + conn_timeout;
    // 未鉴权连接独立限流 + 短首行超时，防止半开连接占满全部 64 并发许可构成 DoS（BUG-462）。
    let (reader, mut writer) = stream.into_split();
    let Some(unauth_permit) = quota.try_acquire_unauth() else {
        return write_resp(
            &mut writer,
            BridgeResponse::err("环回 MCP 待鉴权连接已达上限，请稍后重试"),
        )
        .await;
    };
    let read_deadline = tokio::time::Instant::now() + conn_timeout.min(READ_REQ_TIMEOUT);
    let read_res =
        tokio::time::timeout_at(read_deadline, read_bounded_utf8_line(reader, MAX_REQ_BYTES)).await;
    drop(unauth_permit);
    let Ok(read_res) = read_res else {
        return;
    };
    let line = match read_res {
        Ok(line) => line,
        Err(BoundedLineError::TooLarge) => {
            return write_resp(&mut writer, BridgeResponse::err("请求载荷超出上限")).await;
        }
        Err(BoundedLineError::InvalidUtf8) => {
            let err = BridgeResponse::err("请求格式无效: 非法 UTF-8 编码");
            return write_resp(&mut writer, err).await;
        }
        Err(BoundedLineError::Eof | BoundedLineError::Io(_)) => return,
    };

    let resp = match serde_json::from_str::<BridgeRequest>(&line) {
        Ok(req) => {
            let Some(session_permit) = quota.try_acquire_session(&req.token) else {
                return write_resp(
                    &mut writer,
                    BridgeResponse::err("当前会话并发工具调用已达上限，请稍后重试"),
                )
                .await;
            };
            // 工具执行放入独立任务并转移双层许可；超时先保留宽限窗口，超宽限上限强制中止并回收许可防永久饿死。
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            let mut exec = tokio::spawn(async move {
                let _global_permit = permit;
                let _session_permit = session_permit;
                let out = handler(req).await;
                let _ = done_tx.send(out);
            });
            let abort_handle = exec.abort_handle();
            let hard_deadline = deadline + exec_abort_grace;
            tokio::spawn(async move {
                if tokio::time::timeout_at(hard_deadline, &mut exec)
                    .await
                    .is_err()
                {
                    warn!("环回 MCP 超时工具超过宽限上限，强制中止并回收并发许可");
                    abort_handle.abort();
                    let _ = exec.await;
                }
            });
            match tokio::time::timeout_at(deadline, done_rx).await {
                Ok(Ok(resp)) => {
                    return write_resp(&mut writer, Into::<BridgeReply>::into(resp)).await;
                }
                Ok(Err(_)) => {
                    warn!("环回 MCP 工具执行异常中断");
                    BridgeResponse::err("工具执行异常中断")
                }
                Err(_) => BridgeResponse::err(
                    "等待工具结果超时；工具仍在 Hub 后台继续执行，请先查询状态再决定是否重试",
                ),
            }
        }
        Err(err) => {
            debug!("解析环回 MCP 请求失败: {err}");
            BridgeResponse::err(format!("请求格式无效: {err}"))
        }
    };
    // 写响应使用独立短超时，防止 exec 刚触及 deadline 时超时提示被已过期 deadline 立即中断。
    write_resp(&mut writer, resp).await;
}

async fn write_resp(writer: &mut tokio::net::tcp::OwnedWriteHalf, reply: impl Into<BridgeReply>) {
    let BridgeReply {
        response: resp,
        delivered,
    } = reply.into();
    let Ok(mut payload) = serde_json::to_string(&resp) else {
        return;
    };
    payload.push('\n');
    if matches!(
        tokio::time::timeout(WRITE_RESP_TIMEOUT, async {
            writer.write_all(payload.as_bytes()).await?;
            writer.flush().await
        })
        .await,
        Ok(Ok(()))
    ) && let Some(confirm) = delivered
    {
        confirm.await;
    }
}

/// 桥接客户端等待超时（`conn_timeout + 5s`），确保客户端晚于服务端超时并收到明确回包。
fn client_rpc_timeout(conn_timeout: Duration) -> Duration {
    conn_timeout.saturating_add(CLIENT_TIMEOUT_SLACK)
}

/// 构造 MCP `initialize` 标准响应载荷。
pub fn initialize_result(server_name: &str, instructions: &str) -> Value {
    json!({
        "protocolVersion": "2024-11-05",
        "capabilities": { "tools": {} },
        "serverInfo": {
            "name": server_name,
            "version": crate::server_version()
        },
        "instructions": instructions
    })
}

/// 运行标准 stdio JSON-RPC 2.0 MCP 桥接循环，直到父 Agent 关闭 stdin。
pub async fn run_stdio_mcp_bridge(
    addr: &str,
    token: &str,
    config: StdioBridgeConfig,
) -> Result<(), String> {
    let loopback: SocketAddr = addr
        .parse()
        .map_err(|err| format!("无效的{}环回地址 {addr}: {err}", config.service_label))?;
    if !loopback.ip().is_loopback() {
        return Err(format!("安全策略拒绝连接非本机环回地址: {addr}"));
    }

    let mut reader = BufReader::new(tokio::io::stdin());
    let mut line_buf = Vec::new();
    let (out_tx, mut out_rx) = mpsc::channel::<Value>(64);
    let mut writer_task = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(reply) = out_rx.recv().await {
            let Ok(mut encoded) = serde_json::to_string(&reply) else {
                continue;
            };
            encoded.push('\n');
            if stdout.write_all(encoded.as_bytes()).await.is_err() || stdout.flush().await.is_err()
            {
                break;
            }
        }
    });

    let token = Arc::new(token.to_owned());
    let init_payload = initialize_result(config.server_name, config.instructions);
    let mut in_flight = tokio::task::JoinSet::new();
    let call_limiter = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));
    let mut stdout_closed = false;
    loop {
        let line_res = tokio::select! {
            biased;
            _ = out_tx.closed() => { stdout_closed = true; break; }
            res = read_stdio_bounded_line(&mut reader, &mut line_buf, MAX_REQ_BYTES) => res.map_err(|err| format!("读取 MCP stdin 失败: {err}"))?,
        };
        let Some(overflow) = line_res else {
            break;
        };
        if out_tx.is_closed() {
            stdout_closed = true;
            break;
        }
        if overflow {
            let err_reply = jsonrpc_err(
                Value::Null,
                -32600,
                "Invalid Request: line too large".into(),
            );
            if out_tx.send(err_reply).await.is_err() {
                stdout_closed = true;
                break;
            }
            continue;
        }
        let reply = match parse_stdio_message(&line_buf) {
            StdioAction::Skip => continue,
            StdioAction::Reply(err_reply) => Some(err_reply),
            StdioAction::Call { id, method, msg } if method == "tools/call" => {
                let Some(tool) = msg
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                else {
                    let err = jsonrpc_err(
                        id,
                        -32602,
                        "Invalid params: name must be a non-empty string".into(),
                    );
                    if out_tx.send(err).await.is_err() {
                        stdout_closed = true;
                        break;
                    }
                    continue;
                };
                let args = match msg.pointer("/params/arguments") {
                    None | Some(Value::Null) => json!({}),
                    Some(v) if v.is_object() => v.clone(),
                    Some(_) => {
                        let err = jsonrpc_err(
                            id,
                            -32602,
                            "Invalid params: arguments must be an object".into(),
                        );
                        if out_tx.send(err).await.is_err() {
                            stdout_closed = true;
                            break;
                        }
                        continue;
                    }
                };
                let Ok(permit) = Arc::clone(&call_limiter).try_acquire_owned() else {
                    let err = jsonrpc_err(id, -32000, "Too many concurrent MCP tool calls".into());
                    if out_tx.send(err).await.is_err() {
                        stdout_closed = true;
                        break;
                    }
                    continue;
                };
                while in_flight.try_join_next().is_some() {}
                let (tx, tok, timeout, label) = (
                    out_tx.clone(),
                    Arc::clone(&token),
                    client_rpc_timeout(config.timeout),
                    config.service_label,
                );
                in_flight.spawn(async move {
                    let _permit = permit;
                    let resp = tokio::select! {
                        biased;
                        _ = tx.closed() => return,
                        r = forward_tool_call(loopback, &tok, tool, args, timeout, label) => r,
                    };
                    let body = json!({ "content": [{ "type": "text", "text": resp.text }], "isError": !resp.ok });
                    let _ = tx.send(jsonrpc_ok(id, body)).await;
                });
                None
            }
            StdioAction::Call { id, method, .. } => Some(match method.as_str() {
                "initialize" => jsonrpc_ok(id, init_payload.clone()),
                "ping" => jsonrpc_ok(id, json!({})),
                "tools/list" => jsonrpc_ok(id, json!({ "tools": config.tools })),
                "resources/list" => jsonrpc_ok(id, json!({ "resources": [] })),
                "resources/templates/list" => jsonrpc_ok(id, json!({ "resourceTemplates": [] })),
                "prompts/list" => jsonrpc_ok(id, json!({ "prompts": [] })),
                _ => jsonrpc_err(id, -32601, format!("Method not found: {method}")),
            }),
        };
        if let Some(r) = reply
            && out_tx.send(r).await.is_err()
        {
            stdout_closed = true;
            break;
        }
    }
    drop(out_tx);
    if stdout_closed {
        in_flight.abort_all();
        let _ = writer_task.await;
        return Ok(());
    }
    while !in_flight.is_empty() {
        tokio::select! {
            biased;
            _ = &mut writer_task => { in_flight.abort_all(); return Ok(()); }
            Some(_) = in_flight.join_next() => {}
        }
    }
    let _ = writer_task.await;
    Ok(())
}

/// 向 Hub 本机环回 RPC 转发单次工具调用（显式限制响应体积与超时）。
pub async fn forward_tool_call(
    addr: SocketAddr,
    token: &str,
    tool: String,
    arguments: Value,
    timeout: Duration,
    label: &str,
) -> BridgeResponse {
    let task = async {
        let mut stream = TcpStream::connect(addr)
            .await
            .map_err(|err| format!("连接 Hub {label}环回服务失败: {err}"))?;
        let mut encoded = serde_json::to_string(&BridgeRequest {
            token: token.to_owned(),
            tool,
            arguments,
        })
        .map_err(|err| err.to_string())?;
        encoded.push('\n');
        let write_err = match stream.write_all(encoded.as_bytes()).await {
            Ok(()) => stream.flush().await.err(),
            Err(err) => Some(err),
        };
        // 超大请求会被服务端提前回包「请求载荷超出上限」并断开，写侧 EPIPE/重置时先尝试读取明确错误（BUG-082）。
        if let Some(ref err) = write_err
            && !matches!(
                err.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
            )
        {
            return Err(format!("发送{label}请求失败: {err}"));
        }
        let resp_line = match read_bounded_utf8_line(stream, MAX_RESP_BYTES).await {
            Ok(line) => line,
            Err(BoundedLineError::TooLarge) => return Err(format!("{label}响应体积超出上限")),
            Err(BoundedLineError::Eof) => {
                if let Some(err) = write_err {
                    return Err(format!("发送{label}请求失败: {err}"));
                }
                return Err(format!("读取{label}响应失败: 连接提前关闭"));
            }
            Err(BoundedLineError::InvalidUtf8) => {
                return Err(format!("读取{label}响应失败: 非法 UTF-8 编码"));
            }
            Err(BoundedLineError::Io(err)) => {
                if let Some(werr) = write_err {
                    return Err(format!("发送{label}请求失败: {werr}"));
                }
                return Err(format!("读取{label}响应失败: {err}"));
            }
        };
        serde_json::from_str::<BridgeResponse>(&resp_line)
            .map_err(|err| format!("解析{label}响应失败: {err}"))
    };
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(text)) => BridgeResponse::err(text),
        Err(_) => BridgeResponse::err(format!("调用 Hub {label}服务超时")),
    }
}

#[cfg(test)]
#[path = "loopback_mcp_tests.rs"]
mod tests;
