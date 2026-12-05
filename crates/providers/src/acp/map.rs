//! ACP 协议消息到标准 `DriverEvent` 的纯映射函数（零 I/O，可独立单测）。

use mesh_protocol::{ApprovalDecision, ExternalMcpServer};
use serde_json::{Value, json};

use crate::process::truncate_chars;
use crate::traits::DriverEvent;

/// ACP `session/new` / `session/load` 返回的可选模型条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AcpModel {
    pub id: String,
    pub name: String,
}

/// 解析后的 ACP 工具权限审批请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedPermission {
    pub tool_name: String,
    pub summary: String,
    pub detail: Option<String>,
    pub allow_option_id: Option<String>,
    pub deny_option_id: Option<String>,
}

/// 从 `session/new` 或 `session/load` 的返回结果中提取可用模型清单。
pub(crate) fn parse_available_models(result: &Value) -> Vec<AcpModel> {
    let mut models = collect_model_entries(
        result
            .get("models")
            .and_then(|v| v.get("availableModels"))
            .and_then(Value::as_array),
        &["modelId", "id"],
    );
    if !models.is_empty() {
        return models;
    }
    let Some(options) = result.get("configOptions").and_then(Value::as_array) else {
        return models;
    };
    for opt in options {
        let is_model = opt.get("category").and_then(Value::as_str) == Some("model")
            || opt.get("id").and_then(Value::as_str) == Some("model");
        if is_model {
            models.extend(collect_model_entries(
                opt.get("options").and_then(Value::as_array),
                &["value"],
            ));
        }
    }
    models
}

/// 将用户请求的模型名映射到 ACP `availableModels` 中的完整 `modelId`。
pub(crate) fn default_resolve_model(requested: &str, available: &[AcpModel]) -> Option<String> {
    let req = requested.trim();
    if req.is_empty() || available.is_empty() {
        return None;
    }
    if let Some(found) = available.iter().find(|m| m.id == req) {
        return Some(found.id.clone());
    }
    let req_lower = req.to_ascii_lowercase();
    if let Some(found) = available
        .iter()
        .find(|m| m.name.eq_ignore_ascii_case(&req_lower) || model_stem(&m.id) == req_lower)
    {
        return Some(found.id.clone());
    }
    if req_lower == "auto"
        && let Some(found) = available
            .iter()
            .find(|m| model_stem(&m.id).starts_with("auto"))
    {
        return Some(found.id.clone());
    }
    // 兼容 CLI 短名（如 `grok-4.7-medium` -> `grok-4.7[...]`）。
    let stripped = strip_effort_suffix(&req_lower);
    if stripped != req_lower
        && let Some(found) = available
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(&stripped) || model_stem(&m.id) == stripped)
    {
        return Some(found.id.clone());
    }
    available
        .iter()
        .find(|m| {
            let stem = model_stem(&m.id);
            stem.starts_with(&stripped) || stripped.starts_with(&stem)
        })
        .map(|m| m.id.clone())
}

/// 将外部 MCP 服务清单转为 ACP `mcpServers` 参数格式。
pub(crate) fn map_mcp_servers(servers: &[ExternalMcpServer]) -> Value {
    let items: Vec<Value> = servers
        .iter()
        .map(|server| {
            let env: Vec<Value> = server
                .env
                .iter()
                .map(|(name, value)| json!({ "name": name, "value": value }))
                .collect();
            json!({
                "name": server.name,
                "command": server.command,
                "args": server.args,
                "env": env,
            })
        })
        .collect();
    Value::Array(items)
}

/// 将 ACP `session/update` 通知参数转换为标准 `DriverEvent` 列表。
pub(crate) fn map_session_update(params: &Value) -> Vec<DriverEvent> {
    let Some(update) = params.get("update") else {
        return Vec::new();
    };
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        "agent_thought_chunk" => extract_chunk_text(update)
            .map(|text| vec![DriverEvent::ThinkingDelta { text }])
            .unwrap_or_default(),
        "agent_message_chunk" => extract_chunk_text(update)
            .map(|text| vec![DriverEvent::TextDelta { text }])
            .unwrap_or_default(),
        "tool_call" => map_tool_started(update),
        "tool_call_update" => map_tool_update(update),
        "usage_update" => map_usage_update(update).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// 解析 ACP `session/request_permission` 反向请求。
pub(crate) fn parse_permission_request(params: &Value) -> ParsedPermission {
    let tool = params.get("toolCall");
    let kind = tool
        .and_then(|t| t.get("kind"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("tool");
    let summary = tool
        .and_then(|t| t.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|text| truncate_chars(text, 160))
        .unwrap_or_else(|| format!("执行 {kind} 操作"));
    let detail = tool
        .and_then(extract_tool_content_text)
        .map(|text| truncate_chars(&text, 400));
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    ParsedPermission {
        tool_name: kind.to_string(),
        summary,
        detail,
        allow_option_id: pick_option_id(options, &["allow_once", "allow_always"]),
        deny_option_id: pick_option_id(options, &["reject_once", "reject_always"]),
    }
}

/// 生成 ACP `session/request_permission` 的响应结果对象。
pub(crate) fn permission_outcome(
    decision: ApprovalDecision,
    allow_option_id: Option<&str>,
    deny_option_id: Option<&str>,
) -> Value {
    let chosen = match decision {
        ApprovalDecision::Allow => allow_option_id,
        ApprovalDecision::Deny => deny_option_id,
    };
    match chosen {
        Some(option_id) => json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
        None => cancelled_outcome(),
    }
}

pub(crate) fn cancelled_outcome() -> Value {
    json!({ "outcome": { "outcome": "cancelled" } })
}

fn collect_model_entries(items: Option<&Vec<Value>>, id_keys: &[&str]) -> Vec<AcpModel> {
    let Some(items) = items else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = id_keys
                .iter()
                .find_map(|key| item.get(*key).and_then(Value::as_str))
                .filter(|id| !id.is_empty())?;
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or(id);
            Some(AcpModel {
                id: id.to_string(),
                name: name.to_string(),
            })
        })
        .collect()
}

fn map_tool_started(update: &Value) -> Vec<DriverEvent> {
    let call_id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("call")
        .to_string();
    let kind = update
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("tool");
    let input_summary = update
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|text| truncate_chars(text, 160))
        .or_else(|| {
            update
                .get("rawInput")
                .map(|raw| truncate_chars(&brief_value(raw), 160))
        })
        .unwrap_or_default();
    vec![DriverEvent::ToolStarted {
        call_id,
        name: kind.to_string(),
        input_summary,
    }]
}

fn map_tool_update(update: &Value) -> Vec<DriverEvent> {
    let ok = match update.get("status").and_then(Value::as_str).unwrap_or("") {
        "completed" => true,
        "failed" | "cancelled" | "error" => false,
        _ => return Vec::new(),
    };
    let call_id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("call")
        .to_string();
    let output_summary = update
        .get("rawOutput")
        .map(|raw| truncate_chars(&brief_value(raw), 160))
        .or_else(|| extract_tool_content_text(update).map(|text| truncate_chars(&text, 160)))
        .unwrap_or_else(|| if ok { "完成".into() } else { "失败".into() });
    vec![DriverEvent::ToolFinished {
        call_id,
        ok,
        output_summary,
    }]
}

fn map_usage_update(update: &Value) -> Option<DriverEvent> {
    let used = update
        .get("used")
        .or_else(|| update.get("usedTokens"))
        .and_then(Value::as_u64)?;
    let limit = update
        .get("size")
        .or_else(|| update.get("contextLimit"))
        .and_then(Value::as_u64);
    Some(DriverEvent::ContextUpdated { used, limit })
}

fn extract_chunk_text(update: &Value) -> Option<String> {
    let content = update.get("content")?;
    let text = content
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| content.as_str())?;
    (!text.is_empty()).then(|| text.to_string())
}

fn extract_tool_content_text(obj: &Value) -> Option<String> {
    let items = obj.get("content")?.as_array()?;
    let parts: Vec<&str> = items
        .iter()
        .filter_map(|item| {
            item.get("content")
                .and_then(|inner| inner.get("text"))
                .and_then(Value::as_str)
                .or_else(|| item.get("text").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn brief_value(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        let trimmed = text.trim();
        return if trimmed.is_empty() {
            "完成".into()
        } else {
            trimmed.to_string()
        };
    }
    for key in ["stdout", "command", "path", "content", "message", "stderr", "error"] {
        if let Some(text) = value
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return text.to_string();
        }
    }
    let raw = value.to_string();
    if raw == "null" || raw == "{}" { "完成".into() } else { raw }
}

fn pick_option_id(options: &[Value], preferred_kinds: &[&str]) -> Option<String> {
    preferred_kinds.iter().find_map(|target| {
        options
            .iter()
            .find(|opt| opt.get("kind").and_then(Value::as_str) == Some(*target))
            .and_then(|opt| opt.get("optionId").and_then(Value::as_str))
            .map(str::to_string)
    })
}

fn model_stem(model_id: &str) -> String {
    model_id
        .split('[')
        .next()
        .unwrap_or(model_id)
        .trim()
        .to_ascii_lowercase()
}

fn strip_effort_suffix(name: &str) -> String {
    for suffix in ["-medium", "-high", "-low", "-fast", "-max", "-thinking"] {
        if let Some(base) = name.strip_suffix(suffix)
            && !base.is_empty()
        {
            return base.to_string();
        }
    }
    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_cli_short_model_to_acp_parameterized_id() {
        let models = vec![
            AcpModel {
                id: "auto-smart[optimize_for=balanced]".into(),
                name: "Auto Balance".into(),
            },
            AcpModel {
                id: "grok-4.7[context=256k,reasoning_effort=high,fast=true]".into(),
                name: "grok-4.7".into(),
            },
        ];
        assert_eq!(
            default_resolve_model("grok-4.7-medium", &models).as_deref(),
            Some("grok-4.7[context=256k,reasoning_effort=high,fast=true]")
        );
        assert_eq!(
            default_resolve_model("auto", &models).as_deref(),
            Some("auto-smart[optimize_for=balanced]")
        );
    }

    #[test]
    fn maps_acp_session_updates_and_permission_requests() {
        let thought = map_session_update(&json!({
            "update": { "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "思路" } }
        }));
        assert!(matches!(thought.as_slice(), [DriverEvent::ThinkingDelta { text }] if text == "思路"));

        let text = map_session_update(&json!({
            "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "正文" } }
        }));
        assert!(matches!(text.as_slice(), [DriverEvent::TextDelta { text }] if text == "正文"));

        let started = map_session_update(&json!({
            "update": { "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "`ls Cargo.toml`", "kind": "execute" }
        }));
        assert!(matches!(
            started.as_slice(),
            [DriverEvent::ToolStarted { call_id, name, .. }] if call_id == "c1" && name == "execute"
        ));

        let done = map_session_update(&json!({
            "update": { "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed", "rawOutput": { "stdout": "Cargo.toml\n" } }
        }));
        assert!(matches!(
            done.as_slice(),
            [DriverEvent::ToolFinished { call_id, ok: true, output_summary }] if call_id == "c1" && output_summary == "Cargo.toml"
        ));

        let perm = parse_permission_request(&json!({
            "toolCall": { "kind": "execute", "title": "`echo hi`", "content": [{ "type": "content", "content": { "type": "text", "text": "Not in allowlist" } }] },
            "options": [{ "optionId": "allow-once", "kind": "allow_once" }, { "optionId": "reject-once", "kind": "reject_once" }]
        }));
        assert_eq!(perm.tool_name, "execute");
        assert_eq!(perm.allow_option_id.as_deref(), Some("allow-once"));
        assert_eq!(perm.deny_option_id.as_deref(), Some("reject-once"));
    }
}
