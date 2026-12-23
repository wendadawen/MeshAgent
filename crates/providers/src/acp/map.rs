//! ACP 协议消息到标准 `DriverEvent` 的纯映射函数（零 I/O，可独立单测）。

use crate::json_util::{join_content_text, str_field};
use mesh_protocol::{ApprovalDecision, ExternalMcpServer, TurnUsage};
use serde_json::{Value, json};

use crate::process::{TOOL_PAYLOAD_GUARD_CHARS, truncate_chars};
use crate::session_kit::{brief_json_text, brief_json_value};
use crate::traits::{DriverEvent, TurnInput};

const ACP_BRIEF_KEYS: &[&str] = &[
    "diff",
    "patch",
    "stdout",
    "output",
    "combinedOutput",
    "combined_output",
    "command",
    "CommandLine",
    "command_line",
    "commandLine",
    "query",
    "pattern",
    "url",
    "file_path",
    "filePath",
    "TargetFile",
    "AbsolutePath",
    "path",
    "content",
    "message",
    "stderr",
    "error",
];

/// 客户端在 `initialize` 中声明的能力（开启表单 `elicitation`，绝不声明 `fs.writeTextFile`）。
pub(crate) fn client_capabilities() -> Value {
    json!({ "elicitation": { "form": {} } })
}

/// 从 `initialize` 回包检测服务端是否声明支持 `session/resume`。
pub(crate) fn detect_resume_capability(init_result: &Value) -> bool {
    init_result
        .get("agentCapabilities")
        .and_then(|c| {
            c.pointer("/sessionCapabilities/resume")
                .or_else(|| c.pointer("/session_capabilities/resume"))
        })
        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
}

/// 解析 `X.Y.Z` 语义版本号（兼容 `v1.5.26`、`agy_acp_server_1.5.26` 等前缀）。
pub(crate) fn parse_semver(raw: &str) -> Option<(u32, u32, u32)> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("agy_acp_server_")
        .or_else(|| trimmed.strip_prefix('v'))
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let start = stripped.find(|c: char| c.is_ascii_digit())?;
    let mut parts = stripped[start..].split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    Some((major, minor, patch))
}

/// 判断版本字符串是否达到指定最低版本。
pub(crate) fn version_at_least(raw: Option<&str>, min: (u32, u32, u32)) -> bool {
    raw.and_then(parse_semver).is_some_and(|v| v >= min)
}

/// 判断 `session/update` 是否为子代理转发到父会话流的内部工具事件（`<childUuid>:<toolCallId>`）。
pub(crate) fn is_forwarded_child_tool_update(params: &Value) -> bool {
    let Some(update) = params.get("update") else {
        return false;
    };
    if !matches!(
        str_field(update, "sessionUpdate"),
        Some("tool_call" | "tool_call_update" | "tool_call_content_chunk")
    ) {
        return false;
    }
    let Some(call_id) = str_field(update, "toolCallId") else {
        return false;
    };
    let Some((prefix, suffix)) = call_id.split_once(':') else {
        return false;
    };
    if suffix.trim().is_empty() || uuid::Uuid::parse_str(prefix).is_err() {
        return false;
    }
    let session_id = str_field(params, "sessionId").map(str::trim).unwrap_or("");
    !prefix.eq_ignore_ascii_case(session_id)
}

/// 将额外 `_meta` 对象深度合并至会话请求参数中，避免覆盖既有扩展字段。
pub(crate) fn merge_session_meta(params: &mut Value, extra_meta: &Value) {
    let (Some(obj), Some(extra)) = (params.as_object_mut(), extra_meta.as_object()) else {
        return;
    };
    let meta = obj.entry("_meta".to_string()).or_insert_with(|| json!({}));
    merge_json_objects(meta, extra);
}

fn merge_json_objects(target: &mut Value, src: &serde_json::Map<String, Value>) {
    let Some(dst) = target.as_object_mut() else {
        *target = Value::Object(src.clone());
        return;
    };
    for (k, v) in src {
        if let (Some(dst_val), Some(src_obj)) = (dst.get_mut(k), v.as_object())
            && dst_val.is_object()
        {
            merge_json_objects(dst_val, src_obj);
        } else {
            dst.insert(k.clone(), v.clone());
        }
    }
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

/// ACP 服务端声明的系统提示词注入模式（根据 `initialize` 回包能力自动协商）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcpSystemPromptMode {
    /// ACP 规范原生 `sessionCapabilities.systemPrompt`（`mode: "append"`）。
    StandardAppend,
    /// Antigravity 扩展 `_meta.antigravity.systemPrompt.append`。
    AntigravityAppend,
}

/// 从 ACP `initialize` 响应解析服务端支持的系统提示词注入方式；不支持时返回 `None`。
pub(crate) fn detect_system_prompt_mode(init_result: &Value) -> Option<AcpSystemPromptMode> {
    let caps = init_result.get("agentCapabilities");
    let has_standard = caps
        .and_then(|c| {
            c.pointer("/sessionCapabilities/systemPrompt")
                .or_else(|| c.pointer("/session_capabilities/systemPrompt"))
        })
        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false));
    if has_standard {
        return Some(AcpSystemPromptMode::StandardAppend);
    }
    let has_antigravity = caps
        .and_then(|c| c.pointer("/_meta/antigravity/systemPrompt/append"))
        .and_then(Value::as_bool)
        == Some(true);
    has_antigravity.then_some(AcpSystemPromptMode::AntigravityAppend)
}

/// 按协商模式将系统提示词附加到 ACP `session/new` 或 `session/load` 参数中。
pub(crate) fn attach_session_system_prompt(
    params: &mut Value,
    mode: Option<AcpSystemPromptMode>,
    system_prompt: Option<&str>,
) {
    let Some(mode) = mode else {
        return;
    };
    let Some(prompt) = system_prompt.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    match mode {
        AcpSystemPromptMode::StandardAppend => {
            if let Some(obj) = params.as_object_mut() {
                obj.insert(
                    "systemPrompt".into(),
                    json!({
                        "mode": "append",
                        "content": [{ "type": "text", "text": prompt }],
                    }),
                );
            }
        }
        AcpSystemPromptMode::AntigravityAppend => {
            merge_session_meta(
                params,
                &json!({ "antigravity": { "systemPrompt": { "append": prompt } } }),
            );
        }
    }
}

/// 构造 ACP `session/prompt` 内容块。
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
        "cachedReadTokens",
        "cache_read_tokens",
        "cachedInputTokens",
        "cache_read_input_tokens",
    ]);
    let cache_creation_tokens = pick(&[
        "cacheCreationTokens",
        "cachedWriteTokens",
        "cache_creation_tokens",
        "cacheWriteTokens",
        "cache_creation_input_tokens",
    ]);
    let raw_input = pick(&["inputTokens", "input_tokens"]);
    let raw_output = pick(&["outputTokens", "output_tokens"]);
    let output_tokens = if raw_output > 0 {
        raw_output
    } else {
        pick(&["thoughtTokens", "thought_tokens"])
    };
    let explicit_total = usage
        .get("totalTokens")
        .or_else(|| usage.get("total_tokens"))
        .and_then(Value::as_u64);
    let cached_total = cache_read_tokens.saturating_add(cache_creation_tokens);
    // Agy 等 ACP 驱动将 `inputTokens` 上报为未命中缓存的纯增量输入（`raw_input + cached + output == total`），
    // 需还原为协议约定的总输入口径（缓存字段作为 `input_tokens` 子集）；已含缓存口径的驱动则保持不变。
    let input_tokens = if cached_total > 0
        && explicit_total
            == Some(
                raw_input
                    .saturating_add(cached_total)
                    .saturating_add(output_tokens),
            ) {
        raw_input.saturating_add(cached_total)
    } else {
        raw_input.max(cached_total)
    };
    let total_tokens = explicit_total.unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    if total_tokens == 0 && input_tokens == 0 && output_tokens == 0 {
        return None;
    }
    Some(TurnUsage {
        input_tokens,
        output_tokens,
        total_tokens,
        cache_read_tokens,
        cache_creation_tokens,
        inferences: None,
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

/// 将 ACP `session/update` 转为标准 `DriverEvent`；若终态更新缺少前置 `tool_call`，自动补发 `ToolStarted`。
pub(crate) fn map_session_update_with_state(
    params: &Value,
    tool_already_started: bool,
) -> Vec<DriverEvent> {
    let Some(update) = params.get("update") else {
        return Vec::new();
    };
    let kind = str_field(update, "sessionUpdate").unwrap_or("");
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

fn extract_tool_input_summary(update: &Value) -> Option<String> {
    str_field(update, "title")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|text| truncate_chars(text, TOOL_PAYLOAD_GUARD_CHARS))
        .or_else(|| {
            update
                .get("rawInput")
                .map(|v| brief_json_value(v, ACP_BRIEF_KEYS))
                .filter(|s| !s.is_empty())
                .map(|raw| truncate_chars(&raw, TOOL_PAYLOAD_GUARD_CHARS))
        })
}

fn map_tool_started(update: &Value) -> Vec<DriverEvent> {
    let call_id = str_field(update, "toolCallId")
        .unwrap_or("call")
        .to_string();
    let kind = str_field(update, "kind")
        .filter(|s| !s.is_empty())
        .unwrap_or("tool");
    let input_summary = extract_tool_input_summary(update).unwrap_or_default();
    vec![DriverEvent::ToolStarted {
        call_id,
        name: kind.to_string(),
        input_summary,
    }]
}

fn map_tool_update(update: &Value, tool_already_started: bool) -> Vec<DriverEvent> {
    let exit_code = update
        .get("rawOutput")
        .and_then(|out| out.get("exitCode").or_else(|| out.get("exit_code")))
        .and_then(Value::as_i64);
    let ok = match str_field(update, "status").unwrap_or("") {
        // agy run_command 在非零退出码时仍可能上报 completed，必须以 exitCode 为准判败。
        "completed" => exit_code.is_none_or(|code| code == 0),
        "failed" | "cancelled" | "error" => false,
        _ => return Vec::new(),
    };
    let call_id = str_field(update, "toolCallId")
        .unwrap_or("call")
        .to_string();
    let raw_output = update.get("rawOutput");
    let raw_text = raw_output.and_then(|v| brief_json_text(v, ACP_BRIEF_KEYS));
    let diff_content = ok
        .then(|| crate::diff_util::extract_acp_diff_content(update))
        .flatten();
    let chosen = match (raw_text, diff_content) {
        (Some(raw), _) if crate::diff_util::looks_like_unified_diff(&raw) => Some(raw),
        (_, Some(diff)) => Some(diff),
        (Some(raw), None) => Some(raw),
        (None, None) => extract_tool_content_text(update).or_else(|| {
            raw_output
                .map(|v| brief_json_value(v, ACP_BRIEF_KEYS))
                .filter(|s| !s.is_empty())
        }),
    };
    let output_summary = chosen
        .map(|s| truncate_chars(&s, TOOL_PAYLOAD_GUARD_CHARS))
        .unwrap_or_default();
    let mut events = Vec::new();
    if !tool_already_started {
        events.extend(map_tool_started(update));
    }
    let backfill_input = tool_already_started
        .then(|| extract_tool_input_summary(update))
        .flatten();
    events.push(DriverEvent::ToolFinished {
        call_id,
        ok,
        output_summary,
        input_summary: backfill_input,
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
    let text = str_field(content, "text").or_else(|| content.as_str())?;
    (!text.is_empty()).then(|| text.to_string())
}

fn extract_tool_content_text(obj: &Value) -> Option<String> {
    let items = obj.get("content")?.as_array()?;
    join_content_text(items.iter().filter_map(|item| {
        item.get("content")
            .and_then(|inner| str_field(inner, "text"))
            .or_else(|| str_field(item, "text"))
            .map(str::trim)
    }))
    .or_else(|| crate::diff_util::extract_acp_diff_content(obj))
}

fn pick_option_id(options: &[Value], preferred_kinds: &[&str]) -> Option<String> {
    preferred_kinds.iter().find_map(|target| {
        options
            .iter()
            .find(|opt| str_field(opt, "kind") == Some(*target))
            .and_then(|opt| str_field(opt, "optionId"))
            .map(str::to_string)
    })
}

/// 白名单校验 ACP `stopReason`：仅 `"end_turn"` 视作正常成功，其余非取消结束均返回可读错误。
pub(crate) fn stop_reason_error(reason: &str) -> Option<mesh_protocol::ErrorPayload> {
    let detail = match reason {
        "end_turn" => return None,
        "max_tokens" => "本轮回复达到模型输出上限被截断（max_tokens）".to_string(),
        "max_turn_requests" => "本轮工具调用次数达到上限已中止（max_turn_requests）".to_string(),
        "refusal" => "模型拒绝响应本次请求（refusal）".to_string(),
        other => format!("模型以异常原因结束本轮回复（{other}）"),
    };
    Some(mesh_protocol::ErrorPayload::new(
        mesh_protocol::ErrorCode::TurnFailed,
        detail,
    ))
}

#[cfg(test)]
#[path = "map_tests.rs"]
mod tests;
