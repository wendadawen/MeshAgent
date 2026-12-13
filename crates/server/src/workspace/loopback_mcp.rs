//! 通用本机环回 MCP 宿主与标准 stdio 桥接底座。
//!
//! 统一提供并发限流 NDJSON 环回短连接服务、标准 JSON-RPC 2.0 stdio MCP 桥接循环、
//! 以及常量时间令牌校验原语，供 `workspace::bg_mcp` 与上层 `team` 直接复用。

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore, mpsc};
use tracing::debug;

const MAX_REQ_BYTES: usize = 2 * 1024 * 1024;
const MAX_RESP_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONCURRENT_CONNS: usize = 64;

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

/// stdio MCP 桥接进程静态元信息配置。
pub struct StdioBridgeConfig {
    pub server_name: &'static str,
    pub instructions: &'static str,
    pub tools: Value,
    pub timeout: Duration,
    pub service_label: &'static str,
}

/// 常量时间令牌比对，拒绝空令牌并消除按字节短路的时序侧信道。
pub fn constant_time_token_eq(expected: &str, actual: &str) -> bool {
    let (a, b) = (expected.as_bytes(), actual.as_bytes());
    !a.is_empty() && bool::from(a.ct_eq(b))
}

/// 启动本机环回 NDJSON 监听循环，限制并发连接数、请求体积与单连接超时。
pub async fn serve_loopback_rpc<F, Fut>(
    listener: TcpListener,
    shutdown: Arc<Notify>,
    conn_timeout: Duration,
    handler: Arc<F>,
) where
    F: Fn(BridgeRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = BridgeResponse> + Send + 'static,
{
    let limiter = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));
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
        let handler = Arc::clone(&handler);
        tokio::spawn(async move {
            let _permit = permit;
            handle_conn(stream, conn_timeout, handler).await;
        });
    }
}

async fn handle_conn<F, Fut>(stream: TcpStream, conn_timeout: Duration, handler: Arc<F>)
where
    F: Fn(BridgeRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = BridgeResponse> + Send + 'static,
{
    let deadline = tokio::time::Instant::now() + conn_timeout;
    let (reader, mut writer) = stream.into_split();
    // 先套用字节上限再读行，彻底杜绝无换行大数据流在检查前触发 OOM。
    let mut limited = BufReader::new(reader.take((MAX_REQ_BYTES + 1) as u64));
    let mut line = String::new();
    let Ok(read) = tokio::time::timeout_at(deadline, limited.read_line(&mut line)).await else {
        return;
    };
    match read {
        Ok(0) | Err(_) => return,
        Ok(n) if n > MAX_REQ_BYTES => {
            let _ = write_resp(
                &mut writer,
                BridgeResponse {
                    ok: false,
                    text: "请求载荷超出上限".into(),
                },
            )
            .await;
            return;
        }
        Ok(_) => {}
    }

    let resp = match serde_json::from_str::<BridgeRequest>(&line) {
        Ok(req) => match tokio::time::timeout_at(deadline, handler(req)).await {
            Ok(resp) => resp,
            Err(_) => return,
        },
        Err(err) => {
            debug!("解析环回 MCP 请求失败: {err}");
            BridgeResponse {
                ok: false,
                text: format!("请求格式无效: {err}"),
            }
        }
    };
    let _ = tokio::time::timeout_at(deadline, write_resp(&mut writer, resp)).await;
}

async fn write_resp(writer: &mut tokio::net::tcp::OwnedWriteHalf, resp: BridgeResponse) {
    let Ok(mut payload) = serde_json::to_string(&resp) else {
        return;
    };
    payload.push('\n');
    let _ = writer.write_all(payload.as_bytes()).await;
    let _ = writer.flush().await;
}

/// 构造 MCP `initialize` 标准响应载荷。
pub fn initialize_result(server_name: &str, instructions: &str) -> Value {
    json!({
        "protocolVersion": "2024-11-05",
        "capabilities": { "tools": {} },
        "serverInfo": {
            "name": server_name,
            "version": env!("CARGO_PKG_VERSION")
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

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let (out_tx, mut out_rx) = mpsc::channel::<Value>(64);

    // 独立写协程串行刷新 stdout，允许多个 `tools/call` 并发转发不发生队头阻塞。
    let writer_task = tokio::spawn(async move {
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
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|err| format!("读取 MCP stdin 失败: {err}"))?
    {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg = match serde_json::from_str::<Value>(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let _ = out_tx
                    .send(json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": -32700, "message": format!("Parse error: {err}") }
                    }))
                    .await;
                continue;
            }
        };
        let Some(id) = msg.get("id").filter(|v| !v.is_null()).cloned() else {
            // 通知类消息（如 notifications/initialized）无需回包。
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        match method {
            "initialize" => {
                let _ = out_tx
                    .send(json!({ "jsonrpc": "2.0", "id": id, "result": init_payload }))
                    .await;
            }
            "ping" => {
                let _ = out_tx
                    .send(json!({ "jsonrpc": "2.0", "id": id, "result": {} }))
                    .await;
            }
            "tools/list" => {
                let _ = out_tx
                    .send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "tools": config.tools }
                    }))
                    .await;
            }
            "resources/list" => {
                let _ = out_tx
                    .send(json!({ "jsonrpc": "2.0", "id": id, "result": { "resources": [] } }))
                    .await;
            }
            "resources/templates/list" => {
                let _ = out_tx
                    .send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "resourceTemplates": [] }
                    }))
                    .await;
            }
            "prompts/list" => {
                let _ = out_tx
                    .send(json!({ "jsonrpc": "2.0", "id": id, "result": { "prompts": [] } }))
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
                let timeout = config.timeout;
                let label = config.service_label;
                tokio::spawn(async move {
                    let resp =
                        forward_tool_call(loopback, &tok, tool, arguments, timeout, label).await;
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
                        "error": {
                            "code": -32601,
                            "message": format!("Method not found: {method}")
                        }
                    }))
                    .await;
            }
        }
    }
    drop(out_tx);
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
        stream
            .write_all(encoded.as_bytes())
            .await
            .map_err(|err| format!("发送{label}请求失败: {err}"))?;
        stream
            .flush()
            .await
            .map_err(|err| format!("刷新{label}请求失败: {err}"))?;
        let mut reader = BufReader::new(stream.take((MAX_RESP_BYTES + 1) as u64));
        let mut resp_line = String::new();
        let n = reader
            .read_line(&mut resp_line)
            .await
            .map_err(|err| format!("读取{label}响应失败: {err}"))?;
        if n > MAX_RESP_BYTES {
            return Err(format!("{label}响应体积超出上限"));
        }
        serde_json::from_str::<BridgeResponse>(&resp_line)
            .map_err(|err| format!("解析{label}响应失败: {err}"))
    };
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(text)) => BridgeResponse { ok: false, text },
        Err(_) => BridgeResponse {
            ok: false,
            text: format!("调用 Hub {label}服务超时"),
        },
    }
}
