//! Codex `app-server` 协议消息到标准 `DriverEvent` 的纯映射函数（零 I/O，可单测）。

use crate::json_util::{join_content_text, str_field};
use mesh_protocol::{ExternalMcpServer, ModelInfo, PermissionMode};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::codex::tools::map_tool_started;
use crate::process::{TOOL_PAYLOAD_GUARD_CHARS, truncate_chars};
use crate::question::{ParsedQuestionSet, parse_question_or_prompt, parse_structured_questions};
use crate::traits::{DriverEvent, TurnInput};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedCodexApproval {
    pub tool_name: String,
    pub summary: String,
    pub detail: Option<String>,
}

/// 与其余驱动一致：不进 Codex 的 OS 沙箱，以本机用户权限运行，仅靠权限档位把关。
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

/// 构造 Codex `thread/start` 或 `thread/resume` 请求参数（携带可选 `developerInstructions` 与 `serviceTier`）。
pub(crate) fn build_thread_params(
    resume_id: Option<&str>,
    cwd: &str,
    model: &str,
    policy: &str,
    developer_instructions: Option<&str>,
    fast: bool,
    mcp_servers: &[ExternalMcpServer],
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
    let model = model.trim();
    if !model.is_empty() && !model.eq_ignore_ascii_case("default") {
        params["model"] = Value::String(model.to_string());
    }
    if fast {
        params["serviceTier"] = Value::String("fast".to_string());
    }
    if let Some(instructions) = developer_instructions
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        params["developerInstructions"] = Value::String(instructions.to_string());
    }
    // 只交给对应的 MCP 子进程，不进 Codex 自身环境，因此变量名无需设限。
    let mcp_env: serde_json::Map<String, Value> =
        crate::codex::launch::launchable_servers(mcp_servers)
            .filter(|server| !server.env.is_empty())
            .map(|server| {
                let env: serde_json::Map<String, Value> = server
                    .env
                    .iter()
                    .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                    .collect();
                (
                    format!("mcp_servers.{}.env", server.name.trim()),
                    env.into(),
                )
            })
            .collect();
    if !mcp_env.is_empty() {
        params["config"] = Value::Object(mcp_env);
    }
    params
}

/// 构造 Codex `turn/start` 的 `input` 内容项列表（文本 + 最多 16 张已校验栅格图片，V50-367）。
pub(crate) fn build_turn_input(input: &TurnInput) -> Value {
    let mut items = Vec::with_capacity(
        1 + input
            .images
            .len()
            .min(crate::session_kit::MAX_IMAGE_ATTACHMENTS),
    );
    if !input.text.is_empty() {
        items.push(json!({ "type": "text", "text": input.text }));
    }
    for (mime, clean) in input.valid_images() {
        let url = format!("data:{mime};base64,{clean}");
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
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if id.to_ascii_lowercase().starts_with("gpt-image-") {
            continue;
        }
        let label = trimmed_field(item, "displayName").unwrap_or(id);
        let mut efforts: Vec<String> = Vec::new();
        if let Some(arr) = item
            .get("supportedReasoningEfforts")
            .and_then(Value::as_array)
        {
            for e in arr {
                if let Some(eff) = str_field(e, "reasoningEffort")
                    .or_else(|| e.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && !efforts.iter().any(|x| x.eq_ignore_ascii_case(eff))
                {
                    efforts.push(eff.to_string());
                }
            }
        }
        let default_effort = if efforts.is_empty() {
            None
        } else {
            trimmed_field(item, "defaultReasoningEffort")
                .and_then(|def| {
                    efforts
                        .iter()
                        .find(|e| e.eq_ignore_ascii_case(def))
                        .cloned()
                })
                .or_else(|| efforts.first().cloned())
        };
        let supports_image = item
            .get("inputModalities")
            .and_then(Value::as_array)
            .map(|mods| {
                mods.iter()
                    .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("image")))
            })
            .unwrap_or(true);
        let supports_fast = item_supports_fast(item);
        if !models
            .iter()
            .any(|m: &ModelInfo| m.id.eq_ignore_ascii_case(id))
        {
            models.push(ModelInfo {
                id: id.to_string(),
                label: label.to_string(),
                efforts,
                default_effort,
                supports_fast,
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

/// 识别 `serviceTiers` 或 `additionalSpeedTiers` 中包含 `"fast"` / `"priority"` 的加速档模型。
fn item_supports_fast(item: &Value) -> bool {
    let is_fast = |v: &Value| {
        v.as_str()
            .or_else(|| str_field(v, "id"))
            .is_some_and(|s| s.eq_ignore_ascii_case("fast") || s.eq_ignore_ascii_case("priority"))
    };
    ["serviceTiers", "additionalSpeedTiers"]
        .into_iter()
        .filter_map(|key| item.get(key).and_then(Value::as_array))
        .any(|arr| arr.iter().any(is_fast))
}

pub(crate) fn map_notification(method: &str, params: &Value) -> Vec<DriverEvent> {
    match method {
        "item/started" => map_tool_started(params),
        "thread/tokenUsage/updated" => map_token_usage(params).into_iter().collect(),
        _ => Vec::new(),
    }
}

fn trimmed_field<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    str_field(params, key)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(crate) fn parse_approval_request(method: &str, params: &Value) -> Option<ParsedCodexApproval> {
    match method {
        "item/commandExecution/requestApproval" => {
            let cmd = trimmed_field(params, "command")
                .or_else(|| trimmed_field(params, "parsedCmd"))
                .unwrap_or("执行命令");
            let detail = trimmed_field(params, "reason")
                .map(|s| truncate_chars(s, TOOL_PAYLOAD_GUARD_CHARS));
            Some(ParsedCodexApproval {
                tool_name: "shell".into(),
                summary: truncate_chars(cmd, TOOL_PAYLOAD_GUARD_CHARS),
                detail,
            })
        }
        "item/fileChange/requestApproval" => {
            let detail = trimmed_field(params, "reason")
                .map(|s| truncate_chars(s, TOOL_PAYLOAD_GUARD_CHARS));
            let summary = trimmed_field(params, "grantRoot")
                .map(|root| format!("修改文件 ({root})"))
                .unwrap_or_else(|| "修改项目文件".into());
            Some(ParsedCodexApproval {
                tool_name: "edit".into(),
                summary: truncate_chars(&summary, TOOL_PAYLOAD_GUARD_CHARS),
                detail,
            })
        }
        _ => None,
    }
}

/// 解析 Codex `item/tool/requestUserInput` 提问请求（支持单题与多题数组）。
pub(crate) fn parse_user_question(params: &Value) -> Option<ParsedQuestionSet> {
    parse_question_or_prompt(params, Some("answer"))
}

/// 完成帧对本条正文的补齐策略；只有仍在通道尾部的草稿允许被完整替换。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TextCompletion {
    Skip,
    Fresh,
    Streamed {
        prefix: Option<String>,
        tail_chars: Option<usize>,
        streamed_bytes: usize,
        tail_anchor: Option<String>,
    },
}

/// 解析 Codex `item/completed` 中的 `agentMessage`（覆盖新版 `request_user_input_async` 与非流式正文回退）。
pub(super) fn map_agent_message_completed(
    params: &Value,
    completion: TextCompletion,
) -> Vec<DriverEvent> {
    let Some(item) = params.get("item") else {
        return Vec::new();
    };
    let kind = str_field(item, "type").unwrap_or("");
    if completion == TextCompletion::Skip || !kind.eq_ignore_ascii_case("agentMessage") {
        return Vec::new();
    }
    if let Some(raw_questions) = item.get("questions").and_then(Value::as_array)
        && let Some(parsed) = parse_structured_questions(raw_questions)
    {
        return vec![DriverEvent::QuestionRequested {
            question_id: Uuid::new_v4().to_string(),
            items: parsed.items,
            deferred: true,
        }];
    }
    let Some(mut text) = extract_agent_message_text(item) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let TextCompletion::Streamed {
        prefix,
        tail_chars,
        streamed_bytes,
        tail_anchor,
    } = completion
    {
        if let Some(prefix) = prefix.as_deref()
            && let Some(suffix) = text.strip_prefix(prefix)
        {
            text = suffix.to_owned();
        } else if let Some(chars) = tail_chars {
            out.push(DriverEvent::StreamRollback {
                channel: mesh_protocol::StreamChannel::Text,
                chars,
            });
        } else if let Some(anchor) = tail_anchor.as_deref()
            && text.len() > streamed_bytes
            && let Some(head) = text.get(..streamed_bytes)
            && head.ends_with(anchor)
            && let Some(suffix) = text.get(streamed_bytes..)
        {
            // 超大封口草稿凭尾部字节锚点无损补齐完成帧新增后缀。
            text = suffix.to_owned();
        } else {
            // 工具边界之后不能跨段回滚，也不能拼接不匹配的快照。
            return out;
        }
    }
    if !text.is_empty() {
        out.push(DriverEvent::TextDelta { text });
    }
    out
}

fn extract_agent_message_text(item: &Value) -> Option<String> {
    if let Some(text) = str_field(item, "text").filter(|s| !s.is_empty()) {
        return Some(text.to_owned());
    }
    let items = item.get("content")?.as_array()?;
    join_content_text(items.iter().filter_map(|block| str_field(block, "text")))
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
    let cache_read = current
        .get("cachedInputTokens")
        .or_else(|| current.get("cached_input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let raw_in = current
        .get("inputTokens")
        .or_else(|| current.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .max(cache_read);
    let raw_out = current
        .get("outputTokens")
        .or_else(|| current.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let computed = raw_in.saturating_add(raw_out);
    let used = current
        .get("totalTokens")
        .or_else(|| current.get("total_tokens"))
        .and_then(Value::as_u64)
        .map(|t| t.max(computed))
        .or_else(|| (computed > 0).then_some(computed))
        .filter(|&n| n > 0);
    match used {
        Some(used) => Some(DriverEvent::ContextUpdated { used, limit }),
        None => limit.map(|limit| DriverEvent::ContextWindow { limit }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_codex_model_modalities_and_efforts() {
        let models = parse_model_list(&json!({
            "data": [{
                "id": "gpt-5",
                "displayName": "GPT-5",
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
    fn maps_codex_usage_and_completion() {
        assert!(
            map_notification("item/agentMessage/delta", &json!({ "delta": "你好" })).is_empty()
        );
        assert_eq!(
            crate::codex::error_map::parse_turn_completed_classified(
                &json!({ "turn": { "status": "completed" } }),
            ),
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
        let events = map_agent_message_completed(&completed, TextCompletion::Fresh);
        assert!(matches!(
            events.as_slice(),
            [DriverEvent::QuestionRequested { items, deferred: true, .. }]
                if items.len() == 1 && items[0].prompt == "选哪个？" && items[0].options.len() == 2
        ));

        let plain = json!({
            "item": {
                "type": "agentMessage",
                "content": [{ "type": "text", "text": "未流式直出文本" }]
            }
        });
        assert!(matches!(
            map_agent_message_completed(&plain, TextCompletion::Fresh).as_slice(),
            [DriverEvent::TextDelta { text }] if text == "未流式直出文本"
        ));
        assert!(
            map_agent_message_completed(
                &plain,
                TextCompletion::Streamed {
                    prefix: Some("未流式直出文本".into()),
                    tail_chars: None,
                    streamed_bytes: 0,
                    tail_anchor: None,
                }
            )
            .is_empty()
        );
    }

    #[test]
    fn builds_codex_thread_params_with_developer_instructions() {
        let start = build_thread_params(
            None,
            "/repo",
            "gpt-5",
            "never",
            Some("mesh rule"),
            true,
            &[],
        );
        assert_eq!(start["cwd"], "/repo");
        assert_eq!(start["model"], "gpt-5");
        assert_eq!(start["serviceTier"], "fast");
        assert_eq!(start["developerInstructions"], "mesh rule");
        assert!(start.get("threadId").is_none());

        let resume = build_thread_params(
            Some("thr-1"),
            "/repo",
            "default",
            "untrusted",
            Some("  "),
            false,
            &[],
        );
        assert_eq!(resume["threadId"], "thr-1");
        assert_eq!(resume["excludeTurns"], true);
        assert!(resume.get("model").is_none());
        assert!(resume.get("serviceTier").is_none());
        assert!(resume.get("developerInstructions").is_none());
    }

    #[test]
    fn thread_params_scope_mcp_env_to_each_server() {
        let server = |name: &str, env: &[(&str, &str)]| ExternalMcpServer {
            name: name.into(),
            command: "/bin/true".into(),
            args: vec![],
            env: env
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
        };
        let servers = [
            server("a", &[("HTTP_PROXY", "http://127.0.0.1:1"), ("PATH", "/a")]),
            server("b", &[("HTTP_PROXY", "http://127.0.0.1:2")]),
            server("plain", &[]),
        ];
        for resume_id in [None, Some("thr-1")] {
            let params =
                build_thread_params(resume_id, "/repo", "gpt-5", "never", None, false, &servers);
            assert_eq!(
                params["config"],
                json!({
                    "mcp_servers.a.env": { "HTTP_PROXY": "http://127.0.0.1:1", "PATH": "/a" },
                    "mcp_servers.b.env": { "HTTP_PROXY": "http://127.0.0.1:2" },
                })
            );
        }
        let none = build_thread_params(None, "/repo", "gpt-5", "never", None, false, &[]);
        assert!(none.get("config").is_none());
    }
}
