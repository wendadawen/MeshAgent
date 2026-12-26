//! ACP 协议消息到标准 `DriverEvent` 的纯映射函数（零 I/O，可独立单测）。

use crate::json_util::{join_content_text, str_field};
use mesh_protocol::{ExternalMcpServer, TurnUsage};
use serde_json::{Value, json};

use super::permission::resolve_acp_tool_name;
use crate::process::{TOOL_PAYLOAD_GUARD_CHARS, truncate_chars};
use crate::session_kit::{brief_json_text, brief_json_value, trim_non_empty};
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

/// 解析 `X.Y.Z` 语义版本号（跳过名称内无关数字如 `antigravity2 1.4.0` 或 `(v2) 1.5.30`）。
pub(crate) fn parse_semver(raw: &str) -> Option<(u32, u32, u32)> {
    let trimmed = raw.trim();
    for token in trimmed.split(|c: char| {
        c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | ':' | '/')
    }) {
        if token.is_empty() {
            continue;
        }
        let candidate = token
            .strip_prefix("agy_acp_server_")
            .or_else(|| token.strip_prefix('v'))
            .or_else(|| token.strip_prefix('V'))
            .unwrap_or(token);
        // 必须包含 `.` 且以数字开头，避免把 `antigravity2` 或 `(v2)` 误判为主版本号。
        if !candidate.contains('.') || !candidate.bytes().next().is_some_and(|b| b.is_ascii_digit())
        {
            continue;
        }
        let mut parts = candidate.split('.');
        let Ok(major) = parts.next()?.parse::<u32>() else {
            continue;
        };
        let Some(minor_raw) = parts.next() else {
            continue;
        };
        let minor_digits: String = minor_raw
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let Ok(minor) = minor_digits.parse::<u32>() else {
            continue;
        };
        let patch = parts
            .next()
            .map(|p| {
                p.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
            })
            .and_then(|p| p.parse::<u32>().ok())
            .unwrap_or(0);
        return Some((major, minor, patch));
    }
    None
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
    let thought_tokens = pick(&["thoughtTokens", "thought_tokens"]);
    let output_tokens = if raw_output > 0 {
        raw_output
    } else {
        thought_tokens
    };
    let explicit_total = usage
        .get("totalTokens")
        .or_else(|| usage.get("total_tokens"))
        .and_then(Value::as_u64);
    let cached_total = cache_read_tokens.saturating_add(cache_creation_tokens);
    // Agy 等 ACP 驱动将 `inputTokens` 上报为未命中缓存的纯增量输入（`raw_input + cached + output == total`
    // 或含独立 `thoughtTokens` 口径 `raw_input + cached + output + thought == total`），
    // 需还原为协议约定的总输入口径（缓存字段作为 `input_tokens` 子集）；已含缓存口径的驱动则保持不变。
    let split_base = raw_input
        .saturating_add(cached_total)
        .saturating_add(output_tokens);
    let split_with_thought =
        (raw_output > 0 && thought_tokens > 0).then(|| split_base.saturating_add(thought_tokens));
    let input_tokens = if cached_total > 0
        && (explicit_total == Some(split_base)
            || split_with_thought.is_some_and(|t| explicit_total == Some(t)))
    {
        raw_input.saturating_add(cached_total)
    } else {
        raw_input.max(cached_total)
    };
    let computed_total = input_tokens.saturating_add(output_tokens);
    let total_tokens = explicit_total.unwrap_or(computed_total).max(computed_total);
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

/// 裁剪、滤空并按首次出现名称去重外部 MCP 服务列表（供 ACP `mcpServers` 与 Agy `_meta` 共享）。
pub(crate) fn sanitize_mcp_servers(servers: &[ExternalMcpServer]) -> Vec<ExternalMcpServer> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(servers.len());
    for server in servers {
        let name = server.name.trim();
        let command = server.command.trim();
        if name.is_empty() || command.is_empty() || !seen.insert(name.to_owned()) {
            continue;
        }
        out.push(ExternalMcpServer {
            name: name.to_owned(),
            command: command.to_owned(),
            args: server.args.clone(),
            env: server.env.clone(),
        });
    }
    out
}

/// 将外部 MCP 服务清单转为 ACP `mcpServers` 参数格式。
pub(crate) fn map_mcp_servers(servers: &[ExternalMcpServer]) -> Value {
    let items: Vec<Value> = sanitize_mcp_servers(servers)
        .into_iter()
        .map(|server| {
            let env: Vec<Value> = server
                .env
                .into_iter()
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

fn extract_locations_summary(update: &Value) -> Option<String> {
    let locs = update.get("locations")?.as_array()?;
    let paths: Vec<&str> = locs
        .iter()
        .filter_map(|loc| {
            str_field(loc, "path")
                .or_else(|| str_field(loc, "uri"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .collect();
    (!paths.is_empty()).then(|| truncate_chars(&paths.join(", "), TOOL_PAYLOAD_GUARD_CHARS))
}

pub(super) fn extract_tool_input_summary(update: &Value) -> Option<String> {
    str_field(update, "title")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|text| truncate_chars(text, TOOL_PAYLOAD_GUARD_CHARS))
        .or_else(|| {
            update
                .get("rawInput")
                .and_then(|v| brief_json_text(v, ACP_BRIEF_KEYS))
                .map(|raw| truncate_chars(&raw, TOOL_PAYLOAD_GUARD_CHARS))
        })
        .or_else(|| extract_locations_summary(update))
        .or_else(|| {
            update
                .get("rawInput")
                .map(|v| brief_json_value(v, ACP_BRIEF_KEYS))
                .filter(|s| !s.is_empty())
                .map(|raw| truncate_chars(&raw, TOOL_PAYLOAD_GUARD_CHARS))
        })
}

pub(super) fn normalize_tool_call_id(update: &Value) -> String {
    match update.get("toolCallId") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => "call".to_owned(),
    }
}

fn map_tool_started(update: &Value) -> Vec<DriverEvent> {
    let call_id = normalize_tool_call_id(update);
    let kind = str_field(update, "kind")
        .filter(|s| !s.is_empty())
        .unwrap_or("tool");
    let raw_title = str_field(update, "title").map(str::trim).unwrap_or("");
    let input_summary = extract_tool_input_summary(update).unwrap_or_default();
    let name = resolve_acp_tool_name(Some(update), kind, raw_title, update.get("rawInput"));
    vec![DriverEvent::ToolStarted {
        call_id,
        name,
        input_summary,
    }]
}

pub(super) fn map_tool_update(update: &Value, tool_already_started: bool) -> Vec<DriverEvent> {
    let raw_output = update.get("rawOutput");
    let exit_code = raw_output.and_then(|out| {
        ["exitCode", "exit_code"]
            .into_iter()
            .find_map(|key| out.get(key).and_then(Value::as_i64))
    });
    let is_mcp_error = raw_output
        .and_then(|out| {
            ["isError", "is_error"]
                .into_iter()
                .find_map(|key| out.get(key).and_then(Value::as_bool))
        })
        .unwrap_or(false);
    let ok = match str_field(update, "status").unwrap_or("") {
        // agy run_command 非零退出码或 MCP rawOutput.isError=true 时仍可能上报 completed，必须判败。
        "completed" => exit_code.is_none_or(|code| code == 0) && !is_mcp_error,
        "failed" | "cancelled" | "error" => false,
        _ => return Vec::new(),
    };
    let call_id = normalize_tool_call_id(update);
    let raw_text = raw_output.and_then(extract_raw_output_text);
    let content_text = extract_tool_content_text(update);
    let diff_content = ok
        .then(|| crate::diff_util::extract_acp_diff_content(update))
        .flatten();
    let chosen = match (raw_text, diff_content) {
        (Some(raw), _) if crate::diff_util::looks_like_unified_diff(&raw) => Some(raw),
        (_, Some(diff)) => Some(diff),
        (Some(raw), None) => Some(merge_streamed_stdout_with_stderr(
            raw,
            raw_output,
            content_text.as_deref(),
        )),
        (None, None) => content_text.or_else(|| {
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

/// 在总字符预算内保留尾部错误诊断，避免超长 stdout/chunk 把 stderr 100% 截断丢失。
fn join_with_budget(primary: &str, err: &str, max_chars: usize) -> String {
    let p_len = primary.chars().count();
    let e_len = err.chars().count();
    if p_len + 1 + e_len <= max_chars {
        return format!("{primary}\n{err}");
    }
    let err_cap = e_len.min(max_chars / 2);
    let e_trunc = e_len > err_cap;
    let e_budget = if e_trunc {
        err_cap.saturating_sub(1)
    } else {
        err_cap
    };
    let e_actual = if e_trunc { e_budget + 1 } else { e_len };
    let pri_room = max_chars.saturating_sub(e_actual + 1);
    let p_part = if p_len > pri_room {
        truncate_chars(primary, pri_room.saturating_sub(1))
    } else {
        primary.to_owned()
    };
    let e_part = if e_trunc {
        truncate_chars(err, e_budget)
    } else {
        err.to_owned()
    };
    format!("{p_part}\n{e_part}")
}

fn extract_raw_output_text(raw_output: &Value) -> Option<String> {
    if let Some(s) = raw_output.as_str() {
        return trim_non_empty(Some(s));
    }
    for key in ["diff", "patch", "combinedOutput", "combined_output"] {
        if let Some(val) = trim_non_empty(raw_output.get(key).and_then(Value::as_str)) {
            return Some(val);
        }
    }
    let primary = trim_non_empty(raw_output.get("stdout").and_then(Value::as_str))
        .or_else(|| trim_non_empty(raw_output.get("output").and_then(Value::as_str)))
        .or_else(|| extract_tool_content_text(raw_output));
    let err_out = trim_non_empty(raw_output.get("stderr").and_then(Value::as_str))
        .or_else(|| trim_non_empty(raw_output.get("error").and_then(Value::as_str)));
    match (primary, err_out) {
        (Some(out), Some(err)) if !out.contains(&err) => {
            Some(join_with_budget(&out, &err, TOOL_PAYLOAD_GUARD_CHARS))
        }
        (Some(out), _) => Some(out),
        (None, Some(err)) => Some(err),
        (None, None) => brief_json_text(raw_output, ACP_BRIEF_KEYS),
    }
}

fn merge_streamed_stdout_with_stderr(
    raw: String,
    raw_output: Option<&Value>,
    content_text: Option<&str>,
) -> String {
    let has_primary = raw_output.is_some_and(|v| {
        ["stdout", "output", "combinedOutput", "combined_output"]
            .iter()
            .any(|k| trim_non_empty(v.get(*k).and_then(Value::as_str)).is_some())
    });
    if !has_primary
        && let Some(streamed) = trim_non_empty(content_text)
        && !streamed.contains(&raw)
        && !raw.contains(&streamed)
    {
        return join_with_budget(&streamed, &raw, TOOL_PAYLOAD_GUARD_CHARS);
    }
    raw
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

pub(super) fn extract_tool_content_text(obj: &Value) -> Option<String> {
    let items = obj.get("content")?.as_array()?;
    join_content_text(items.iter().filter_map(|item| {
        item.get("content")
            .and_then(|inner| str_field(inner, "text"))
            .or_else(|| str_field(item, "text"))
            .map(str::trim)
    }))
    .or_else(|| crate::diff_util::extract_acp_diff_content(obj))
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
