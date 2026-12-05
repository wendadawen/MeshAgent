//! Claude Code 双向控制协议（`control_request` / `control_response`）与输入编码。

use mesh_protocol::{ApprovalDecision, ExternalMcpServer, PermissionMode, QuestionOption};
use serde_json::{Value, json};

use crate::claude::map::summarize_input;
use crate::process::{TOOL_PAYLOAD_GUARD_CHARS, truncate_chars};
use crate::traits::TurnInput;

/// 解析后的 Claude 反向工具审批请求（`control_request` / `can_use_tool`）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParsedClaudeApproval {
    pub request_id: String,
    pub tool_name: String,
    pub summary: String,
    pub detail: Option<String>,
    pub input: Value,
}

/// 解析后的 Claude `AskUserQuestion` 提问请求。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParsedClaudeQuestion {
    pub request_id: String,
    pub prompt: String,
    pub options: Vec<QuestionOption>,
    pub input: Value,
}

pub(crate) fn claude_permission_mode(permission: PermissionMode) -> &'static str {
    match permission {
        PermissionMode::Auto => "bypassPermissions",
        PermissionMode::Ask => "default",
    }
}

/// 构造 Claude `stream-json` 用户消息帧（支持纯文本或文本 + 图片块）。
pub(crate) fn build_user_frame(input: &TurnInput) -> Value {
    if input.images.is_empty() {
        return json!({
            "type": "user",
            "message": { "role": "user", "content": input.text }
        });
    }
    let mut blocks = Vec::with_capacity(1 + input.images.len());
    for img in &input.images {
        blocks.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": img.mime_type,
                "data": img.data_base64,
            }
        }));
    }
    if !input.text.is_empty() {
        blocks.push(json!({ "type": "text", "text": input.text }));
    }
    json!({
        "type": "user",
        "message": { "role": "user", "content": blocks }
    })
}

/// 若反向 `can_use_tool` 属于 `AskUserQuestion`，提取提问文本与选项。
pub(crate) fn parse_control_question(msg: &Value) -> Option<ParsedClaudeQuestion> {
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
    let tool = req.get("tool_name").and_then(Value::as_str).unwrap_or("");
    if tool != "AskUserQuestion" && tool != "AskQuestion" {
        return None;
    }
    let input = req.get("input").cloned().unwrap_or_else(|| json!({}));
    let first_q = input
        .get("questions")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first());
    let prompt = first_q
        .and_then(|q| {
            q.get("question")
                .or_else(|| q.get("prompt"))
                .and_then(Value::as_str)
        })
        .or_else(|| input.get("prompt").and_then(Value::as_str))?
        .trim()
        .to_string();
    if prompt.is_empty() {
        return None;
    }
    let options = first_q
        .and_then(|q| q.get("options").and_then(Value::as_array))
        .map(|arr| {
            arr.iter()
                .enumerate()
                .filter_map(|(idx, item)| {
                    let label = item
                        .get("label")
                        .and_then(Value::as_str)
                        .or_else(|| item.as_str())?
                        .trim();
                    if label.is_empty() {
                        return None;
                    }
                    let id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("opt-{idx}"));
                    Some(QuestionOption {
                        id,
                        label: label.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(ParsedClaudeQuestion {
        request_id,
        prompt,
        options,
        input,
    })
}

/// 构造回复 `AskUserQuestion` 的 `control_response`（将用户回答写入 `updatedInput.answers`）。
pub(crate) fn build_question_response(
    request_id: &str,
    original_input: &Value,
    prompt_key: &str,
    answer: &str,
) -> Value {
    let mut updated = original_input.clone();
    if let Some(obj) = updated.as_object_mut() {
        obj.insert("answers".into(), json!({ prompt_key: answer }));
    }
    build_permission_response(request_id, ApprovalDecision::Allow, &updated, false)
}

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
        .map(|s| truncate_chars(s, TOOL_PAYLOAD_GUARD_CHARS));
    Some(ParsedClaudeApproval {
        request_id,
        tool_name,
        summary,
        detail,
        input,
    })
}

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

pub(crate) fn build_control_request(request_id: &str, request: Value) -> Value {
    json!({
        "type": "control_request",
        "request_id": request_id,
        "request": request,
    })
}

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
            json!({ "command": server.command, "args": server.args, "env": env }),
        );
    }
    serde_json::to_string(&json!({ "mcpServers": map })).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_approval_and_question_control_requests() {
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
        assert_eq!(parsed.tool_name, "Bash");
        let allow = build_permission_response(
            &parsed.request_id,
            ApprovalDecision::Allow,
            &parsed.input,
            false,
        );
        assert_eq!(allow["response"]["response"]["behavior"], "allow");

        let q = json!({
            "type": "control_request",
            "request_id": "q-1",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "AskUserQuestion",
                "input": {
                    "questions": [{ "question": "选择方案？", "options": [{ "label": "A" }, { "label": "B" }] }]
                }
            }
        });
        let parsed_q = parse_control_question(&q).expect("should parse question");
        assert_eq!(parsed_q.prompt, "选择方案？");
        assert_eq!(parsed_q.options.len(), 2);
    }
}
