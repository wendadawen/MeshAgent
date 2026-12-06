//! ACP 协议消息到标准 `DriverEvent` 的纯映射函数（零 I/O，可独立单测）。

use mesh_protocol::{ApprovalDecision, ExternalMcpServer, TurnUsage};
use serde_json::{Value, json};

use crate::process::{TOOL_PAYLOAD_GUARD_CHARS, truncate_chars};
use crate::traits::{DriverEvent, TurnInput};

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

/// 将「模型族 + 推理强度 + 快速档 + 思考模式」映射到 ACP `availableModels` 中的真实 `modelId`。
pub(crate) fn default_resolve_model(
    requested: &str,
    effort: Option<&str>,
    fast: bool,
    thinking: bool,
    available: &[AcpModel],
) -> Option<String> {
    let req = requested.trim();
    if req.is_empty() || available.is_empty() {
        return None;
    }
    let req_lower = req.to_ascii_lowercase();
    let effort_lower = effort
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(str::to_ascii_lowercase);

    // 1) 优先匹配带思考/强度/快速后缀的精确组合（兼容 `-thinking-high` 与 `-high-thinking` 两种命名）。
    let mut candidates = Vec::new();
    if thinking {
        if let Some(ref eff) = effort_lower {
            if fast {
                candidates.push(format!("{req_lower}-thinking-{eff}-fast"));
                candidates.push(format!("{req_lower}-{eff}-thinking-fast"));
            }
            candidates.push(format!("{req_lower}-thinking-{eff}"));
            candidates.push(format!("{req_lower}-{eff}-thinking"));
        }
        if fast {
            candidates.push(format!("{req_lower}-thinking-fast"));
        }
        candidates.push(format!("{req_lower}-thinking"));
    }
    if let Some(ref eff) = effort_lower {
        if fast {
            candidates.push(format!("{req_lower}-{eff}-fast"));
        }
        candidates.push(format!("{req_lower}-{eff}"));
    }
    if fast {
        candidates.push(format!("{req_lower}-fast"));
    }
    candidates.push(req_lower.clone());
    for cand in &candidates {
        if let Some(found) = available
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(cand) || m.name.eq_ignore_ascii_case(cand))
        {
            return Some(found.id.clone());
        }
    }

    // 2) 参数化模型 ID（如 Cursor ACP 的 `grok-4.7[context=256k,reasoning_effort=high,fast=true]`）：按基础名匹配并按需重写括号参数。
    let base = strip_effort_suffix(&req_lower);
    if let Some(found) = available.iter().find(|m| {
        let stem = model_stem(&m.id);
        stem == req_lower
            || stem == base
            || m.name.eq_ignore_ascii_case(&base)
            || (req_lower == "auto" && stem.starts_with("auto"))
    }) {
        return Some(found.id.clone());
    }

    available
        .iter()
        .find(|m| {
            let stem = model_stem(&m.id);
            stem.starts_with(&base) || base.starts_with(&stem)
        })
        .map(|m| m.id.clone())
}

/// 构造 ACP `session/prompt` 内容块（支持文本与图片附件）。
pub(crate) fn build_prompt_blocks(input: &TurnInput) -> Value {
    let mut blocks = Vec::with_capacity(1 + input.images.len());
    if !input.text.is_empty() {
        blocks.push(json!({ "type": "text", "text": input.text }));
    }
    for img in &input.images {
        blocks.push(json!({
            "type": "image",
            "data": img.data_base64,
            "mimeType": img.mime_type,
        }));
    }
    if blocks.is_empty() {
        blocks.push(json!({ "type": "text", "text": "" }));
    }
    Value::Array(blocks)
}

/// 从 ACP `session/prompt` 响应中提取本轮 token 用量（含可选缓存读写字段）。
pub(crate) fn parse_prompt_usage(result: &Value) -> Option<TurnUsage> {
    let usage = result.get("usage")?;
    let pick = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| usage.get(*k).and_then(Value::as_u64))
            .unwrap_or(0)
    };
    let cache_read_tokens = pick(&[
        "cacheReadTokens",
        "cache_read_tokens",
        "cachedInputTokens",
        "cache_read_input_tokens",
    ]);
    let cache_creation_tokens = pick(&[
        "cacheCreationTokens",
        "cache_creation_tokens",
        "cacheWriteTokens",
        "cache_creation_input_tokens",
    ]);
    let input_tokens = pick(&["inputTokens", "input_tokens"])
        .max(cache_read_tokens.saturating_add(cache_creation_tokens));
    let output_tokens = pick(&["outputTokens", "output_tokens"]);
    let total_tokens = usage
        .get("totalTokens")
        .or_else(|| usage.get("total_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    if total_tokens == 0 && input_tokens == 0 && output_tokens == 0 {
        return None;
    }
    Some(TurnUsage {
        input_tokens,
        output_tokens,
        total_tokens,
        cache_read_tokens,
        cache_creation_tokens,
    })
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
        .map(|text| truncate_chars(text, TOOL_PAYLOAD_GUARD_CHARS))
        .unwrap_or_default();
    let detail = tool
        .and_then(extract_tool_content_text)
        .map(|text| truncate_chars(&text, TOOL_PAYLOAD_GUARD_CHARS));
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
    items
        .into_iter()
        .flatten()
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
    // Cursor 把本机钩子执行（如 hookAdditionalContexts）也报成工具调用，并非模型行为，不上报。
    if kind.starts_with("hook") {
        return Vec::new();
    }
    let input_summary = update
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|text| truncate_chars(text, TOOL_PAYLOAD_GUARD_CHARS))
        .or_else(|| {
            update
                .get("rawInput")
                .map(|raw| truncate_chars(&brief_value(raw), TOOL_PAYLOAD_GUARD_CHARS))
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
        .map(|raw| truncate_chars(&brief_value(raw), TOOL_PAYLOAD_GUARD_CHARS))
        .or_else(|| {
            extract_tool_content_text(update).map(|t| truncate_chars(&t, TOOL_PAYLOAD_GUARD_CHARS))
        })
        .unwrap_or_default();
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
        .or_else(|| update.get("totalTokens"))
        .or_else(|| update.get("contextWindow"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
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
    let parts: Vec<&str> = obj
        .get("content")?
        .as_array()?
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
        return trimmed.to_string();
    }
    for key in [
        "stdout", "command", "path", "content", "message", "stderr", "error",
    ] {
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
    if raw == "null" || raw == "{}" {
        String::new()
    } else {
        raw
    }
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
    for suffix in [
        "-extra-high",
        "-minimal",
        "-medium",
        "-xhigh",
        "-none",
        "-high",
        "-low",
        "-fast",
        "-max",
        "-thinking",
    ] {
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
    fn resolves_family_plus_effort_to_acp_model_id() {
        let models = vec![
            AcpModel {
                id: "gemini-4-neon-high".into(),
                name: "Gemini 4 Neon (High)".into(),
            },
            AcpModel {
                id: "grok-4.7[context=256k,reasoning_effort=high,fast=true]".into(),
                name: "grok-4.7".into(),
            },
        ];
        assert_eq!(
            default_resolve_model("gemini-4-neon", Some("high"), false, false, &models).as_deref(),
            Some("gemini-4-neon-high")
        );
        assert_eq!(
            default_resolve_model("grok-4.7", Some("medium"), false, false, &models).as_deref(),
            Some("grok-4.7[context=256k,reasoning_effort=high,fast=true]")
        );
        let thinking_models = vec![
            AcpModel {
                id: "claude-opus-5-high".into(),
                name: "Claude Opus 5 1M".into(),
            },
            AcpModel {
                id: "claude-opus-5-thinking-high-fast".into(),
                name: "Claude Opus 5 1M Thinking Fast".into(),
            },
            AcpModel {
                id: "claude-4.6-opus-max-thinking".into(),
                name: "Claude Opus 4.6 1M Max Thinking".into(),
            },
        ];
        assert_eq!(
            default_resolve_model("claude-opus-5", Some("high"), true, true, &thinking_models)
                .as_deref(),
            Some("claude-opus-5-thinking-high-fast")
        );
        assert_eq!(
            default_resolve_model(
                "claude-opus-5",
                Some("high"),
                false,
                false,
                &thinking_models
            )
            .as_deref(),
            Some("claude-opus-5-high")
        );
        assert_eq!(
            default_resolve_model(
                "claude-4.6-opus",
                Some("max"),
                false,
                true,
                &thinking_models
            )
            .as_deref(),
            Some("claude-4.6-opus-max-thinking")
        );
    }

    #[test]
    fn maps_acp_session_updates_and_permission_requests() {
        let thought = map_session_update(&json!({
            "update": { "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "思路" } }
        }));
        assert!(
            matches!(thought.as_slice(), [DriverEvent::ThinkingDelta { text }] if text == "思路")
        );

        let hook = map_session_update(&json!({
            "update": { "sessionUpdate": "tool_call", "toolCallId": "h1", "kind": "hookAdditionalContexts", "title": "" }
        }));
        assert!(hook.is_empty());

        let done = map_session_update(&json!({
            "update": { "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed", "rawOutput": { "stdout": "Cargo.toml\n" } }
        }));
        assert!(matches!(
            done.as_slice(),
            [DriverEvent::ToolFinished { call_id, ok: true, output_summary }] if call_id == "c1" && output_summary == "Cargo.toml"
        ));

        let ctx = map_session_update(&json!({
            "update": { "sessionUpdate": "usage_update", "used": 15887, "size": 1048576 }
        }));
        assert!(matches!(
            ctx.as_slice(),
            [DriverEvent::ContextUpdated {
                used: 15887,
                limit: Some(1048576)
            }]
        ));

        let usage = parse_prompt_usage(
            &json!({ "usage": { "inputTokens": 100, "cacheReadTokens": 80, "outputTokens": 25, "totalTokens": 125 } }),
        );
        assert_eq!(
            usage,
            Some(TurnUsage {
                input_tokens: 100,
                output_tokens: 25,
                total_tokens: 125,
                cache_read_tokens: 80,
                cache_creation_tokens: 0,
            })
        );
    }
}
