//! Claude Code 双向控制协议（`control_request` / `control_response`）与 MCP 配置编码。

use mesh_protocol::{ApprovalDecision, ExternalMcpServer, PermissionMode};
use serde_json::{Value, json};

use crate::claude::map::summarize_input;
use crate::process::truncate_chars;

/// 解析后的 Claude 反向工具审批请求（`control_request` / `can_use_tool`）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParsedClaudeApproval {
    pub request_id: String,
    pub tool_name: String,
    pub summary: String,
    pub detail: Option<String>,
    pub input: Value,
}

/// 将权限档位映射为 Claude Code 权限模式字符串。
pub(crate) fn claude_permission_mode(permission: PermissionMode) -> &'static str {
    match permission {
        PermissionMode::Auto => "bypassPermissions",
        PermissionMode::Ask => "default",
    }
}

/// 解析入站 `control_request` 是否为工具审批请求（`subtype == "can_use_tool"`）。
pub(crate) fn parse_control_approval(msg: &Value) -> Option<ParsedClaudeApproval> {
    if msg.get("type").and_then(Value::as_str) != Some("control_request") {
        return None;
    }
    let request_id = msg
        .get("request_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let req = msg.get("request")?;
    if req.get("subtype").and_then(Value::as_str) != Some("can_use_tool") {
        return None;
    }
    let tool_name = req
        .get("tool_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("tool")
        .to_string();
    let input = req.get("input").cloned().unwrap_or_else(|| json!({}));
    let summary_raw = summarize_input(&input);
    let summary = if summary_raw.is_empty() {
        format!("执行 {tool_name}")
    } else {
        summary_raw
    };
    let detail = req
        .get("decision_reason")
        .or_else(|| req.get("description"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 300));
    Some(ParsedClaudeApproval {
        request_id,
        tool_name,
        summary,
        detail,
        input,
    })
}

/// 构造回复给 Claude CLI 的 `control_response` 帧（允许、拒绝或打断）。
pub(crate) fn build_permission_response(
    request_id: &str,
    decision: ApprovalDecision,
    original_input: &Value,
    interrupt: bool,
) -> Value {
    let payload = match decision {
        ApprovalDecision::Allow => json!({
            "behavior": "allow",
            "updatedInput": original_input,
        }),
        ApprovalDecision::Deny => json!({
            "behavior": "deny",
            "message": if interrupt { "用户已打断当前轮次" } else { "用户拒绝执行该工具操作" },
            "interrupt": interrupt,
        }),
    };
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": payload,
        }
    })
}

/// 构造客户端发给 Claude CLI 的 `control_request` 控制指令帧。
pub(crate) fn build_control_request(request_id: &str, request: Value) -> Value {
    json!({
        "type": "control_request",
        "request_id": request_id,
        "request": request,
    })
}

/// 构造回复不支持的反向控制请求的错误帧。
pub(crate) fn build_control_error(request_id: &str, error: &str) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "error",
            "request_id": request_id,
            "error": error,
        }
    })
}

/// 将外部 MCP 配置编码为 Claude `--mcp-config` 接受的 JSON 字符串。
pub(crate) fn encode_mcp_config(servers: &[ExternalMcpServer]) -> Option<String> {
    if servers.is_empty() {
        return None;
    }
    let mut map = serde_json::Map::new();
    for server in servers {
        let env: serde_json::Map<String, Value> = server
            .env
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        map.insert(
            server.name.clone(),
            json!({
                "command": server.command,
                "args": server.args,
                "env": env,
            }),
        );
    }
    serde_json::to_string(&json!({ "mcpServers": map })).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_can_use_tool_control_request_and_builds_responses() {
        let req = json!({
            "type": "control_request",
            "request_id": "req-42",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "Bash",
                "input": { "command": "rm -rf /tmp/demo" },
                "decision_reason": "destructive shell command"
            }
        });
        let parsed = parse_control_approval(&req).expect("should parse approval");
        assert_eq!(parsed.request_id, "req-42");
        assert_eq!(parsed.tool_name, "Bash");
        assert_eq!(parsed.summary, "rm -rf /tmp/demo");
        assert_eq!(parsed.detail.as_deref(), Some("destructive shell command"));

        let allow = build_permission_response(
            &parsed.request_id,
            ApprovalDecision::Allow,
            &parsed.input,
            false,
        );
        assert_eq!(allow["type"], "control_response");
        assert_eq!(allow["response"]["request_id"], "req-42");
        assert_eq!(allow["response"]["response"]["behavior"], "allow");
        assert_eq!(
            allow["response"]["response"]["updatedInput"]["command"],
            "rm -rf /tmp/demo"
        );

        let deny = build_permission_response(
            &parsed.request_id,
            ApprovalDecision::Deny,
            &parsed.input,
            true,
        );
        assert_eq!(deny["response"]["response"]["behavior"], "deny");
        assert_eq!(deny["response"]["response"]["interrupt"], true);
    }
}
