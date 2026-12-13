//! `mesh-server mcp-bridge` 标准 stdio MCP 桥接进程：供 4 家 Agent 统一以 stdio 方式调用 Hub 总控能力。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use crate::team::TEAM_MCP_NAME;
use crate::team::rpc::{BridgeRequest, BridgeResponse};
use crate::team::schema::tool_definitions;

const RPC_CALL_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RESP_BYTES: usize = 4 * 1024 * 1024;

/// 运行 stdio MCP 桥接循环，直到父 Agent 关闭 stdin。
pub async fn run_mcp_bridge(addr: &str, token: &str) -> Result<(), String> {
    let loopback: SocketAddr = addr
        .parse()
        .map_err(|err| format!("无效的总控环回地址 {addr}: {err}"))?;
    if !loopback.ip().is_loopback() {
        return Err(format!("安全策略拒绝连接非本机环回地址: {addr}"));
    }

    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let (out_tx, mut out_rx) = mpsc::channel::<Value>(64);

    // 独立写协程串行刷新 stdout，允许多个 `tools/call` 并发转发不发生队头阻塞。
    let writer_task = tokio::spawn(async move {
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
                    .send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "tools": {} },
                            "serverInfo": {
                                "name": TEAM_MCP_NAME,
                                "version": env!("CARGO_PKG_VERSION")
                            },
                            "instructions": "MeshAgent multi-model delegation tools. Prefer mesh_team_* over built-in subagents for parallel, independent, or multi-model subtasks so the user can monitor, approve, and stop child sessions in the UI. Call mesh_team_list_models first, spawn via mesh_team_spawn_child, and collect results with mesh_team_read_child."
                        }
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
                    .send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "tools": tool_definitions() }
                    }))
                    .await;
            }
            "resources/list" => {
                let _ = out_tx
                    .send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "resources": [] }
                    }))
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
                    .send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "prompts": [] }
                    }))
                    .await;
            }
            "tools/call" => {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let tool = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let tx = out_tx.clone();
                let tok = Arc::clone(&token);
                tokio::spawn(async move {
                    let outcome = forward_tool_call(loopback, &tok, tool, arguments).await;
                    let _ = tx
                        .send(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": outcome.text }],
                                "isError": !outcome.ok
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

async fn forward_tool_call(
    addr: SocketAddr,
    token: &str,
    tool: String,
    arguments: Value,
) -> BridgeResponse {
    let task = async {
        let mut stream = TcpStream::connect(addr)
            .await
            .map_err(|err| format!("连接 Hub 总控环回服务失败: {err}"))?;
        let req = BridgeRequest {
            token: token.to_owned(),
            tool,
            arguments,
        };
        let mut encoded = serde_json::to_string(&req).map_err(|err| err.to_string())?;
        encoded.push('\n');
        stream
            .write_all(encoded.as_bytes())
            .await
            .map_err(|err| format!("发送总控请求失败: {err}"))?;
        stream
            .flush()
            .await
            .map_err(|err| format!("刷新总控请求失败: {err}"))?;
        let mut reader = BufReader::new(stream.take((MAX_RESP_BYTES + 1) as u64));
        let mut resp_line = String::new();
        let n = reader
            .read_line(&mut resp_line)
            .await
            .map_err(|err| format!("读取总控响应失败: {err}"))?;
        if n > MAX_RESP_BYTES {
            return Err("总控响应体积超出上限".into());
        }
        serde_json::from_str::<BridgeResponse>(&resp_line)
            .map_err(|err| format!("解析总控响应失败: {err}"))
    };
    match tokio::time::timeout(RPC_CALL_TIMEOUT, task).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(err)) => BridgeResponse {
            ok: false,
            text: err,
        },
        Err(_) => BridgeResponse {
            ok: false,
            text: "调用 Hub 总控服务超时".into(),
        },
    }
}
