//! Codex `app-server` 协议消息到标准 `DriverEvent` 的纯映射函数（零 I/O，可单测）。

use mesh_protocol::{ApprovalDecision, ModelInfo, PermissionMode, QuestionItem, QuestionOption};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::codex::tools::{map_tool_completed, map_tool_started};
use crate::process::{TOOL_PAYLOAD_GUARD_CHARS, truncate_chars};
use crate::question::parse_structured_questions;
use crate::traits::{DriverEvent, TurnInput};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApprovalStyle {
    ItemV2,
    LegacyV1,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedCodexApproval {
    pub style: ApprovalStyle,
    pub tool_name: String,
    pub summary: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedCodexQuestion {
    pub prompt: String,
    pub options: Vec<QuestionOption>,
    pub items: Vec<QuestionItem>,
    pub question_keys: Vec<String>,
}

/// 与其余三家一致：不进 Codex 的 OS 沙箱，以本机用户权限运行，仅靠权限档位把关。
pub(crate) const SANDBOX_MODE: &str = "danger-full-access";

pub(crate) fn sandbox_policy() -> Value {
    json!({ "type": "dangerFullAccess" })
}

/// 无沙箱时 `on-request` 下模型几乎不会主动申请审批，需审批档必须用 `untrusted`
/// （只读安全命令直接放行，其余命令与改文件一律先审批）。
pub(crate) fn approval_policy(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Auto => "never",
        PermissionMode::Ask => "untrusted",
    }
}

pub(crate) fn is_valid_codex_server_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn is_valid_env_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// 构造 Codex `thread/start` 或 `thread/resume` 请求参数（携带可选 `developerInstructions`）。
pub(crate) fn build_thread_params(
    resume_id: Option<&str>,
    cwd: &str,
    model: &str,
    policy: &str,
    developer_instructions: Option<&str>,
) -> Value {
    let mut params = match resume_id {
        Some(existing_id) => json!({
            "threadId": existing_id,
            // 只核对原生线程，不回传 Hub 已保存的历史，避免长会话撑破单帧上限。
            "excludeTurns": true,
            "cwd": cwd,
            "approvalPolicy": policy,
            "sandbox": SANDBOX_MODE,
        }),
        None => json!({
            "cwd": cwd,
            "approvalPolicy": policy,
            "sandbox": SANDBOX_MODE,
        }),
    };
    if !model.trim().is_empty() && model != "default" {
        params["model"] = Value::String(model.to_string());
    }
    if let Some(instructions) = developer_instructions
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        params["developerInstructions"] = Value::String(instructions.to_string());
    }
    params
}

/// 构造 Codex `turn/start` 的 `input` 内容项列表（文本 + 图片）。
pub(crate) fn build_turn_input(input: &TurnInput) -> Value {
    let mut items = Vec::with_capacity(1 + input.images.len());
    if !input.text.is_empty() {
        items.push(json!({ "type": "text", "text": input.text }));
    }
    for img in &input.images {
        let url = format!("data:{};base64,{}", img.mime_type, img.data_base64);
        items.push(json!({ "type": "image", "url": url }));
    }
    if items.is_empty() {
        items.push(json!({ "type": "text", "text": "" }));
    }
    Value::Array(items)
}

/// 解析 `model/list` 返回结果（含推理强度列表、默认强度、上下文上限与图片模态支持）。
pub(crate) fn parse_model_list(result: &Value) -> Vec<ModelInfo> {
    let Some(items) = result.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut models = Vec::new();
    for item in items {
        if item.get("hidden").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(id) = item
            .get("id")
            .or_else(|| item.get("model"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if id.to_ascii_lowercase().starts_with("gpt-image-") {
            continue;
        }
        let label = item
            .get("displayName")
            .and_then(Value::as_str)
            .filter(|label| !label.is_empty())
            .unwrap_or(id);
        let efforts: Vec<String> = item
            .get("supportedReasoningEfforts")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| {
                        e.get("reasoningEffort")
                            .and_then(Value::as_str)
                            .or_else(|| e.as_str())
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let default_effort = item
            .get("defaultReasoningEffort")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| efforts.first().cloned());
        let supports_image = item
            .get("inputModalities")
            .and_then(Value::as_array)
            .map(|mods| {
                mods.iter()
                    .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("image")))
            })
            .unwrap_or(true);
        if !models.iter().any(|m: &ModelInfo| m.id == id) {
            models.push(ModelInfo {
                id: id.to_string(),
                label: label.to_string(),
                efforts,
                default_effort,
                supports_fast: false,
                supports_thinking: false,
                default_thinking: false,
                supports_image,
                context_tiers: Vec::new(),
                default_context_tier: None,
            });
        }
    }
    models
}

pub(crate) fn map_notification(method: &str, params: &Value) -> Vec<DriverEvent> {
    match method {
        "item/agentMessage/delta" => non_empty_str(params, "delta")
            .map(|text| vec![DriverEvent::TextDelta { text }])
            .unwrap_or_default(),
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            non_empty_str(params, "delta")
                .map(|text| vec![DriverEvent::ThinkingDelta { text }])
                .unwrap_or_default()
        }
        "item/started" => map_tool_started(params),
        "item/completed" => map_tool_completed(params),
        "thread/tokenUsage/updated" => map_token_usage(params).into_iter().collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn parse_turn_completed(params: &Value) -> (bool, bool, Option<String>) {
    let turn = params.get("turn").unwrap_or(params);
    let status = turn
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    match status {
        "completed" => (true, false, None),
        "interrupted" | "cancelled" => (false, true, None),
        _ => {
            let err = turn
                .get("error")
                .and_then(|e| {
                    e.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| e.as_str())
                })
                .filter(|msg| !msg.is_empty())
                .map(str::to_string);
            (false, false, err)
        }
    }
}

pub(crate) fn parse_approval_request(method: &str, params: &Value) -> Option<ParsedCodexApproval> {
    match method {
        "item/commandExecution/requestApproval" => {
            let cmd = params
                .get("command")
                .and_then(Value::as_str)
                .or_else(|| params.get("parsedCmd").and_then(Value::as_str))
                .unwrap_or("执行命令");
            let detail = params
                .get("reason")
                .and_then(Value::as_str)
                .map(|s| truncate_chars(s, TOOL_PAYLOAD_GUARD_CHARS));
            Some(ParsedCodexApproval {
                style: ApprovalStyle::ItemV2,
                tool_name: "shell".into(),
                summary: truncate_chars(cmd, TOOL_PAYLOAD_GUARD_CHARS),
                detail,
            })
        }
        "item/fileChange/requestApproval" => {
            let detail = params
                .get("reason")
                .and_then(Value::as_str)
                .map(|s| truncate_chars(s, TOOL_PAYLOAD_GUARD_CHARS));
            let summary = params
                .get("grantRoot")
                .and_then(Value::as_str)
                .map(|root| format!("修改文件 ({root})"))
                .unwrap_or_else(|| "修改项目文件".into());
            Some(ParsedCodexApproval {
                style: ApprovalStyle::ItemV2,
                tool_name: "edit".into(),
                summary: truncate_chars(&summary, TOOL_PAYLOAD_GUARD_CHARS),
                detail,
            })
        }
        "execCommandApproval" | "applyPatchApproval" => Some(ParsedCodexApproval {
            style: ApprovalStyle::LegacyV1,
            tool_name: if method == "execCommandApproval" {
                "shell"
            } else {
                "edit"
            }
            .into(),
            summary: truncate_chars(
                params
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("确认操作"),
                TOOL_PAYLOAD_GUARD_CHARS,
            ),
            detail: None,
        }),
        _ => None,
    }
}

/// 解析 Codex `item/tool/requestUserInput` 提问请求（支持单题与多题数组）。
pub(crate) fn parse_user_question(params: &Value) -> Option<ParsedCodexQuestion> {
    if let Some(arr) = params.get("questions").and_then(Value::as_array)
        && let Some(parsed) = parse_structured_questions(arr)
    {
        return Some(ParsedCodexQuestion {
            prompt: parsed.prompt,
            options: parsed.options,
            items: parsed.items,
            question_keys: parsed.keys,
        });
    }
    let prompt = params
        .get("prompt")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if prompt.is_empty() {
        return None;
    }
    Some(ParsedCodexQuestion {
        prompt,
        options: Vec::new(),
        items: Vec::new(),
        question_keys: vec!["answer".to_owned()],
    })
}

/// 解析 Codex `item/completed` 中的 `agentMessage`（覆盖新版 `request_user_input_async` 与非流式正文回退）。
pub(crate) fn map_agent_message_completed(
    params: &Value,
    already_streamed: bool,
) -> Vec<DriverEvent> {
    let Some(item) = params.get("item") else {
        return Vec::new();
    };
    let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
    if !kind.eq_ignore_ascii_case("agentMessage") {
        return Vec::new();
    }
    if let Some(raw_questions) = item.get("questions").and_then(Value::as_array)
        && let Some(parsed) = parse_structured_questions(raw_questions)
    {
        return vec![DriverEvent::QuestionRequested {
            question_id: Uuid::new_v4().to_string(),
            prompt: parsed.prompt,
            options: parsed.options,
            items: parsed.items,
            deferred: true,
        }];
    }
    if already_streamed {
        return Vec::new();
    }
    extract_agent_message_text(item)
        .map(|text| vec![DriverEvent::TextDelta { text }])
        .unwrap_or_default()
}

fn extract_agent_message_text(item: &Value) -> Option<String> {
    if let Some(text) = item
        .get("text")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(text.to_owned());
    }
    let parts: Vec<&str> = item
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

pub(crate) fn approval_reply(style: ApprovalStyle, decision: ApprovalDecision) -> Value {
    match (style, decision) {
        (ApprovalStyle::ItemV2, ApprovalDecision::Allow) => json!({ "decision": "accept" }),
        (ApprovalStyle::ItemV2, ApprovalDecision::Deny) => json!({ "decision": "decline" }),
        (ApprovalStyle::LegacyV1, ApprovalDecision::Allow) => json!({ "decision": "approved" }),
        (ApprovalStyle::LegacyV1, ApprovalDecision::Deny) => json!({ "decision": "denied" }),
    }
}

pub(crate) fn approval_cancel_reply(style: ApprovalStyle) -> Value {
    match style {
        ApprovalStyle::ItemV2 => json!({ "decision": "cancel" }),
        ApprovalStyle::LegacyV1 => json!({ "decision": "abort" }),
    }
}

fn map_token_usage(params: &Value) -> Option<DriverEvent> {
    let usage = params.get("tokenUsage")?;
    let limit = usage
        .get("modelContextWindow")
        .or_else(|| usage.get("model_context_window"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
    // total 是整条线程的累计开销，缺少 last 时只更新已知窗口规格。
    let current = usage.get("last").unwrap_or(usage);
    let used = current
        .get("totalTokens")
        .or_else(|| current.get("total_tokens"))
        .or_else(|| current.get("inputTokens"))
        .or_else(|| current.get("input_tokens"))
        .and_then(Value::as_u64);
    match used {
        Some(used) => Some(DriverEvent::ContextUpdated { used, limit }),
        None => limit.map(|limit| DriverEvent::ContextWindow { limit }),
    }
}

fn non_empty_str(obj: &Value, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_codex_model_modalities_and_efforts() {
        let models = parse_model_list(&json!({
            "data": [{
                "id": "gpt-5.6-sol",
                "displayName": "GPT-5.6 Sol",
                "contextWindow": 272000,
                "defaultReasoningEffort": "medium",
                "supportedReasoningEfforts": [{ "reasoningEffort": "low" }, { "reasoningEffort": "medium" }, { "reasoningEffort": "high" }],
                "inputModalities": ["text"]
            }]
        }));
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].efforts, vec!["low", "medium", "high"]);
        assert_eq!(models[0].default_effort.as_deref(), Some("medium"));
        assert!(!models[0].supports_image);
    }

    #[test]
    fn maps_codex_deltas_tools_usage_and_completion() {
        let delta = map_notification("item/agentMessage/delta", &json!({ "delta": "你好" }));
        assert!(matches!(delta.as_slice(), [DriverEvent::TextDelta { text }] if text == "你好"));
        assert_eq!(
            parse_turn_completed(&json!({ "turn": { "status": "completed" } })),
            (true, false, None)
        );
        let ctx = map_token_usage(&json!({
            "tokenUsage": {
                "total": { "totalTokens": 44464 },
                "last": { "totalTokens": 22254 },
                "modelContextWindow": 258400
            }
        }));
        assert!(matches!(
            ctx,
            Some(DriverEvent::ContextUpdated {
                used: 22254,
                limit: Some(258400)
            })
        ));
        let missing_last = map_token_usage(&json!({
            "tokenUsage": {
                "last": null,
                "total": { "totalTokens": 27_738_834 },
                "modelContextWindow": 950_000
            }
        }));
        assert!(matches!(
            missing_last,
            Some(DriverEvent::ContextWindow { limit: 950_000 })
        ));
    }

    #[test]
    fn maps_codex_async_user_input_question_without_dropping() {
        let completed = json!({
            "item": {
                "type": "AgentMessage",
                "id": "call_1",
                "delivery": "async",
                "content": [{ "type": "Text", "text": "选哪个？\n- A\n- B" }],
                "questions": [{ "title": "选哪个？", "options": ["A", "B"] }]
            }
        });
        let events = map_agent_message_completed(&completed, false);
        assert!(matches!(
            events.as_slice(),
            [DriverEvent::QuestionRequested { prompt, options, items, deferred: true, .. }]
                if prompt == "选哪个？" && options.len() == 2 && items.len() == 1
        ));

        let plain = json!({
            "item": {
                "type": "agentMessage",
                "content": [{ "type": "text", "text": "未流式直出文本" }]
            }
        });
        assert!(matches!(
            map_agent_message_completed(&plain, false).as_slice(),
            [DriverEvent::TextDelta { text }] if text == "未流式直出文本"
        ));
        assert!(map_agent_message_completed(&plain, true).is_empty());
    }

    #[test]
    fn builds_codex_thread_params_with_developer_instructions() {
        let start = build_thread_params(None, "/repo", "gpt-5", "never", Some("mesh rule"));
        assert_eq!(start["cwd"], "/repo");
        assert_eq!(start["model"], "gpt-5");
        assert_eq!(start["developerInstructions"], "mesh rule");
        assert!(start.get("threadId").is_none());

        let resume =
            build_thread_params(Some("thr-1"), "/repo", "default", "untrusted", Some("  "));
        assert_eq!(resume["threadId"], "thr-1");
        assert_eq!(resume["excludeTurns"], true);
        assert!(resume.get("model").is_none());
        assert!(resume.get("developerInstructions").is_none());
    }
}
