//! `mesh-server mcp-bridge` 标准 stdio MCP 桥接进程：供 4 家 Agent 统一以 stdio 方式调用 Hub 总控能力。

use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::team::TEAM_MCP_NAME;
use crate::team::rpc::{BridgeRequest, BridgeResponse};
use crate::team::tools::tool_definitions;

const RPC_CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// 运行 stdio MCP 桥接循环，直到父 Agent 关闭 stdin。
pub async fn run_mcp_bridge(addr: &str, session_id: &str, token: &str) -> Result<(), String> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut lines = BufReader::new(stdin).lines();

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
        let Some(id) = msg.get("id").cloned() else {
            // 通知类消息（如 notifications/initialized）无需回包。
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let reply = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": TEAM_MCP_NAME,
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tool_definitions() }
            }),
            "resources/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "resources": [] }
            }),
            "resources/templates/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "resourceTemplates": [] }
            }),
            "prompts/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "prompts": [] }
            }),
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
                let outcome = forward_tool_call(addr, session_id, token, tool, arguments).await;
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": outcome.text }],
                        "isError": !outcome.ok
                    }
                })
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("Method not found: {method}")
                }
            }),
        };
        let mut encoded = serde_json::to_string(&reply).map_err(|err| err.to_string())?;
        encoded.push('\n');
        stdout
            .write_all(encoded.as_bytes())
            .await
            .map_err(|err| format!("写入 MCP stdout 失败: {err}"))?;
        stdout
            .flush()
            .await
            .map_err(|err| format!("刷新 MCP stdout 失败: {err}"))?;
    }
    Ok(())
}

async fn forward_tool_call(
    addr: &str,
    session_id: &str,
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
            session_id: session_id.to_owned(),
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
        let mut reader = BufReader::new(stream);
        let mut resp_line = String::new();
        reader
            .read_line(&mut resp_line)
            .await
            .map_err(|err| format!("读取总控响应失败: {err}"))?;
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
