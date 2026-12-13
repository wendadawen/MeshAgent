//! Claude Code 双向控制协议（`control_request` / `control_response`）与输入编码。

use mesh_protocol::{
    ApprovalDecision, ErrorCode, ErrorPayload, ExternalMcpServer, PermissionMode, QuestionItem,
};
use serde_json::{Value, json};

use crate::claude::map::summarize_input;
use crate::process::{TOOL_PAYLOAD_GUARD_CHARS, truncate_chars};
use crate::question::{decode_answers_by_key, parse_structured_questions};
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

/// 解析后的 Claude `AskUserQuestion` 提问请求（支持单题与多题数组）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParsedClaudeQuestion {
    pub request_id: String,
    pub items: Vec<QuestionItem>,
    pub question_keys: Vec<String>,
    pub input: Value,
}

/// Claude CLI 以 `default` 模式运行，并经 stdio 把审批请求回调到宿主，
/// 由 `handle_control_request` 在 `Auto` 模式下毫秒级放行普通工具、同时保留 `AskUserQuestion` 交互提问卡片。
pub(crate) fn claude_permission_mode(_permission: PermissionMode) -> &'static str {
    "default"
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
    if let Some(arr) = input.get("questions").and_then(Value::as_array)
        && let Some(parsed) = parse_structured_questions(arr)
    {
        return Some(ParsedClaudeQuestion {
            request_id,
            items: parsed.items,
            question_keys: parsed.keys,
            input,
        });
    }
    let prompt = input
        .get("prompt")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if prompt.is_empty() {
        return None;
    }
    Some(ParsedClaudeQuestion {
        request_id,
        question_keys: vec![prompt.clone()],
        items: vec![QuestionItem {
            id: "q-0".into(),
            prompt,
            options: Vec::new(),
            multi_select: false,
        }],
        input,
    })
}

/// 构造回复 `AskUserQuestion` 的 `control_response`（将单题或多题用户回答写入 `updatedInput.answers`）。
pub(crate) fn build_question_response(
    request_id: &str,
    original_input: &Value,
    question_keys: &[String],
    answer: &str,
) -> Value {
    let mut updated = original_input.clone();
    if let Some(obj) = updated.as_object_mut() {
        let mut answers = serde_json::Map::new();
        for (key, value) in decode_answers_by_key(question_keys, answer) {
            answers.insert(key, Value::String(value));
        }
        obj.insert("answers".into(), Value::Object(answers));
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

pub(crate) fn build_claude_args(
    resume_id: Option<&str>,
    model: &str,
    effort: Option<&str>,
    permission: PermissionMode,
    mcp_config_path: Option<&str>,
    auto_compact_tokens: Option<&str>,
    system_prompt: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        "--input-format=stream-json".to_string(),
        "--output-format=stream-json".to_string(),
        "--verbose".to_string(),
        "--include-partial-messages".to_string(),
        "--permission-prompts=host".to_string(),
        // 本地 stream-json 宿主通过 stdio 接收 can_use_tool 回调。
        "--permission-prompt-tool=stdio".to_string(),
        "--allow-dangerously-skip-permissions".to_string(),
        "--permission-mode".to_string(),
        claude_permission_mode(permission).to_string(),
        // 显式关闭 Bash 沙箱，避免用户本机配置开启后与其余三家行为不一致。
        "--settings".to_string(),
        r#"{"sandbox":{"enabled":false}}"#.to_string(),
    ];
    if let Some(limit) = auto_compact_tokens.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--autocompact".to_string());
        args.push(limit.to_string());
    }
    if let Some(id) = resume_id.filter(|id| !id.is_empty()) {
        args.push("--resume".to_string());
        args.push(id.to_string());
    }
    if !model.trim().is_empty() && model != "default" {
        args.push("--model".to_string());
        args.push(model.trim().to_string());
    }
    if let Some(eff) = effort.filter(|e| !e.trim().is_empty()) {
        args.push("--effort".to_string());
        args.push(eff.trim().to_string());
    }
    if let Some(mcp_path) = mcp_config_path.filter(|p| !p.is_empty()) {
        args.push("--mcp-config".to_string());
        args.push(mcp_path.to_string());
    }
    if let Some(prompt) = system_prompt.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--append-system-prompt".to_string());
        args.push(prompt.to_string());
    }
    args
}

pub(crate) fn result_error(detail: String) -> ErrorPayload {
    let lower = detail.to_ascii_lowercase();
    let connection = lower.starts_with("api error:")
        && [
            "stream error",
            "unexpected eof",
            "connection closed",
            "connection reset",
            "proxy_error",
            "network error",
        ]
        .iter()
        .any(|reason| lower.contains(reason));
    let code = if connection {
        ErrorCode::AgentConnection
    } else {
        ErrorCode::TurnFailed
    };
    ErrorPayload::new(code, detail)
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
        assert_eq!(parsed_q.items.len(), 1);
        assert_eq!(parsed_q.items[0].prompt, "选择方案？");
        assert_eq!(parsed_q.items[0].options.len(), 2);
    }
}
