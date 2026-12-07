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
    pub allow_is_always: bool,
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
            return Some(rewrite_bracket_params(
                &found.id,
                effort_lower.as_deref(),
                fast,
                thinking,
            ));
        }
    }

    // 2) 参数化模型 ID（如 Cursor ACP 的 `grok-4.7[context=256k,reasoning_effort=high,fast=true]`）：按基础名匹配并按键重写括号参数。
    let base = strip_effort_suffix(&req_lower);
    if let Some(found) = available.iter().find(|m| {
        let stem = model_stem(&m.id);
        stem == req_lower
            || stem == base
            || m.name.eq_ignore_ascii_case(&base)
            || (req_lower == "auto" && stem.starts_with("auto"))
    }) {
        return Some(rewrite_bracket_params(
            &found.id,
            effort_lower.as_deref(),
            fast,
            thinking,
        ));
    }

    // 3) 受控边界正向后缀匹配（禁止反向包含匹配，防止下线型号静默错路由到其他代际模型）。
    let boundary_prefix = format!("{base}-");
    available
        .iter()
        .find(|m| {
            let stem = model_stem(&m.id);
            stem == base || stem.starts_with(&boundary_prefix)
        })
        .map(|m| rewrite_bracket_params(&m.id, effort_lower.as_deref(), fast, thinking))
}

/// 按用户指定的 `effort`/`fast`/`thinking` 重写参数化模型 ID 中的 `[k=v,...]` 片段。
fn rewrite_bracket_params(
    template: &str,
    effort: Option<&str>,
    fast: bool,
    thinking: bool,
) -> String {
    let Some(open) = template.find('[') else {
        return template.to_owned();
    };
    let Some(close_rel) = template[open + 1..].find(']') else {
        return template.to_owned();
    };
    let close = open + 1 + close_rel;
    let inner = &template[open + 1..close];
    let mut parts: Vec<String> = Vec::new();
    let mut has_effort = false;
    let mut has_fast = false;
    let mut has_thinking = false;
    for raw in inner.split(',') {
        let item = raw.trim();
        if item.is_empty() {
            continue;
        }
        if let Some((k, _)) = item.split_once('=') {
            let key = k.trim();
            if key == "reasoning_effort" || key == "effort" {
                has_effort = true;
                if let Some(eff) = effort {
                    parts.push(format!("{key}={eff}"));
                } else {
                    parts.push(item.to_owned());
                }
                continue;
            }
            if key == "fast" {
                has_fast = true;
                parts.push(format!("fast={fast}"));
                continue;
            }
            if key == "thinking" {
                has_thinking = true;
                parts.push(format!("thinking={thinking}"));
                continue;
            }
        }
        parts.push(item.to_owned());
    }
    if !has_effort && let Some(eff) = effort {
        parts.push(format!("reasoning_effort={eff}"));
    }
    if !has_fast && fast {
        parts.push("fast=true".into());
    }
    if !has_thinking && thinking {
        parts.push("thinking=true".into());
    }
    format!(
        "{}[{}]{}",
        &template[..open],
        parts.join(","),
        &template[close + 1..]
    )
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
        cost_usd_micros: None,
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
#[cfg(test)]
pub(crate) fn map_session_update(params: &Value) -> Vec<DriverEvent> {
    map_session_update_with_state(params, true)
}

/// 将 ACP `session/update` 转为标准 `DriverEvent`；若终态更新缺少前置 `tool_call`，自动补发 `ToolStarted`。
pub(crate) fn map_session_update_with_state(
    params: &Value,
    tool_already_started: bool,
) -> Vec<DriverEvent> {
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
        "tool_call_update" => map_tool_update(update, tool_already_started),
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

    let allow_once = pick_option_id(options, &["allow_once"]);
    let allow_always = pick_option_id(options, &["allow_always"]);
    let (allow_option_id, allow_is_always) = match allow_once {
        Some(id) => (Some(id), false),
        None => (allow_always.clone(), allow_always.is_some()),
    };

    let explicit_name = tool
        .and_then(|t| t.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let tool_name = match explicit_name {
        Some(name) => name.to_string(),
        None if matches!(kind, "other" | "tool") && !summary.is_empty() => summary
            .split_whitespace()
            .next()
            .map(str::to_string)
            .unwrap_or_else(|| kind.to_string()),
        None => kind.to_string(),
    };

    ParsedPermission {
        tool_name,
        summary,
        detail,
        allow_option_id,
        allow_is_always,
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

fn map_tool_update(update: &Value, tool_already_started: bool) -> Vec<DriverEvent> {
    let kind = update
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("tool");
    if kind.starts_with("hook") {
        return Vec::new();
    }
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
    let mut events = Vec::new();
    if !tool_already_started {
        events.extend(map_tool_started(update));
    }
    events.push(DriverEvent::ToolFinished {
        call_id,
        ok,
        output_summary,
    });
    events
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
        "stdout", "output", "command", "path", "content", "message", "stderr", "error",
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
#[path = "map_tests.rs"]
mod tests;
