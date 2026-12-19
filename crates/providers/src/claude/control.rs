//! Claude Code 双向控制协议（`control_request` / `control_response`）与输入编码。

use crate::json_util::str_field;
use mesh_protocol::{ApprovalDecision, ErrorCode, ErrorPayload, ExternalMcpServer};
use serde_json::{Value, json};

use crate::claude::dynamic::build_launch_settings_json;
use crate::claude::map::summarize_input;
use crate::claude::result_class::classify_error_code;
use crate::process::{TOOL_PAYLOAD_GUARD_CHARS, truncate_chars};
use crate::question::{ParsedQuestionSet, decode_answers_by_key, parse_question_or_prompt};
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
    pub parsed: ParsedQuestionSet,
    pub input: Value,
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
    if str_field(msg, "type") != Some("control_request") {
        return None;
    }
    let request_id = str_field(msg, "request_id")
        .filter(|s| !s.is_empty())?
        .to_string();
    let req = msg.get("request")?;
    if str_field(req, "subtype") != Some("can_use_tool") {
        return None;
    }
    let tool = str_field(req, "tool_name").unwrap_or("");
    if tool != "AskUserQuestion" && tool != "AskQuestion" {
        return None;
    }
    let input = req.get("input").cloned().unwrap_or_else(|| json!({}));
    let parsed = parse_question_or_prompt(&input, None)?;
    Some(ParsedClaudeQuestion {
        request_id,
        parsed,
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
    if str_field(msg, "type") != Some("control_request") {
        return None;
    }
    let request_id = str_field(msg, "request_id")
        .filter(|s| !s.is_empty())?
        .to_string();
    let req = msg.get("request")?;
    if str_field(req, "subtype") != Some("can_use_tool") {
        return None;
    }
    let tool_name = str_field(req, "tool_name")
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

/// 启动 Claude Code 常驻进程所需的命令行参数上下文。
pub(crate) struct ClaudeLaunchArgs<'a> {
    pub resume_id: Option<&'a str>,
    pub model: &'a str,
    pub effort: Option<&'a str>,
    pub mcp_config_path: Option<&'a str>,
    pub auto_compact_tokens: Option<&'a str>,
    pub system_prompt: Option<&'a str>,
    pub fast: bool,
    pub thinking: bool,
}

pub(crate) fn build_claude_args_with_options(opts: &ClaudeLaunchArgs<'_>) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        "--input-format=stream-json".to_string(),
        "--output-format=stream-json".to_string(),
        "--verbose".to_string(),
        "--include-partial-messages".to_string(),
        "--permission-prompts=host".to_string(),
        // 本地 stream-json 宿主经 stdio 接收 `can_use_tool` 回调，`Auto` 模式下由宿主毫秒级放行普通工具并保留提问卡片。
        "--permission-prompt-tool=stdio".to_string(),
        "--permission-mode".to_string(),
        "default".to_string(),
        // 显式关闭 Bash 沙箱，避免用户本机配置开启后与其余驱动行为不一致，并按需合并 fastMode / alwaysThinkingEnabled。
        "--settings".to_string(),
        build_launch_settings_json(opts.fast, opts.thinking),
    ];
    if let Some(limit) = opts
        .auto_compact_tokens
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        args.push("--autocompact".to_string());
        args.push(limit.to_string());
    }
    if let Some(id) = opts.resume_id.filter(|id| !id.is_empty()) {
        args.push("--resume".to_string());
        args.push(id.to_string());
    }
    if !opts.model.trim().is_empty() && opts.model != "default" {
        args.push("--model".to_string());
        args.push(opts.model.trim().to_string());
    }
    if let Some(eff) = opts.effort.filter(|e| !e.trim().is_empty()) {
        args.push("--effort".to_string());
        args.push(eff.trim().to_string());
    }
    if let Some(mcp_path) = opts.mcp_config_path.filter(|p| !p.is_empty()) {
        args.push("--mcp-config".to_string());
        args.push(mcp_path.to_string());
    }
    if let Some(prompt) = opts.system_prompt.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--append-system-prompt".to_string());
        args.push(prompt.to_string());
    }
    args
}

#[cfg(test)]
pub(crate) fn build_claude_args(
    resume_id: Option<&str>,
    model: &str,
    effort: Option<&str>,
    mcp_config_path: Option<&str>,
    auto_compact_tokens: Option<&str>,
    system_prompt: Option<&str>,
) -> Vec<String> {
    build_claude_args_with_options(&ClaudeLaunchArgs {
        resume_id,
        model,
        effort,
        mcp_config_path,
        auto_compact_tokens,
        system_prompt,
        fast: false,
        thinking: false,
    })
}

#[cfg(test)]
pub(crate) fn result_error(detail: String) -> ErrorPayload {
    result_error_with_code(&detail, None, &[])
}

pub(crate) fn result_error_with_code(
    detail: &str,
    code: Option<ErrorCode>,
    mcp_servers: &[ExternalMcpServer],
) -> ErrorPayload {
    let code = code.unwrap_or_else(|| classify_error_code(detail));
    crate::session_kit::redacted_error(code, detail, mcp_servers)
}

use std::sync::Arc;

use super::conn::{ClaudeState, PendingApproval, PendingQuestion};
use crate::process::redact_mcp_secrets;
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, ProviderError};
use mesh_protocol::PermissionMode;

/// 常驻进程退出或握手前 `result` 帧报错前缀，`resume_session_missing` 据此识别会话缺失类失败。
pub(super) const EXIT_REASON_PREFIX: &str = "Claude 常驻进程";
pub(super) const RESULT_ERROR_PREFIX: &str = "Claude 续聊结果错误";

pub(super) fn exit_reason(state: &ClaudeState, raw_stderr: &str) -> String {
    let stderr = redact_mcp_secrets(raw_stderr, &state.mcp_servers);
    if stderr.is_empty() {
        format!("{EXIT_REASON_PREFIX}已退出")
    } else {
        format!("{EXIT_REASON_PREFIX}退出: {stderr}")
    }
}

/// 判定握手失败是否明确源于旧 `--resume` 会话已不存在（进程退出 stderr 或握手期 `result` 帧带会话缺失特征）。
/// 超时、通道瞬断与启动 I/O 失败均不属于此类，必须保留原 `external_id` 上抛。
pub(super) fn resume_session_missing(err: &ProviderError) -> bool {
    let ProviderError::Process(detail) = err else {
        return false;
    };
    let lowered = detail.to_lowercase();
    (detail.starts_with(EXIT_REASON_PREFIX) || detail.starts_with(RESULT_ERROR_PREFIX))
        && ["no conversation found", "session not found"]
            .iter()
            .any(|marker| lowered.contains(marker))
}

pub(super) async fn resolve_control_response(
    state: &ClaudeState,
    channel: &Arc<NdjsonChannel>,
    msg: &Value,
) {
    let Some(resp) = msg.get("response") else {
        return;
    };
    let Some(req_id) = resp
        .get("request_id")
        .or_else(|| msg.get("request_id"))
        .and_then(Value::as_str)
    else {
        return;
    };
    let owner_ptr = Arc::as_ptr(channel) as usize;
    let waiter = {
        let mut waiters = state
            .control_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if waiters
            .get(req_id)
            .is_some_and(|(ptr, _)| *ptr == owner_ptr)
        {
            waiters.remove(req_id).map(|(_, tx)| tx)
        } else {
            None
        }
    };
    let Some(waiter) = waiter else {
        return;
    };
    if resp.get("subtype").and_then(Value::as_str) == Some("error") {
        let detail = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Claude 控制指令被拒绝");
        let detail = redact_mcp_secrets(detail, &state.mcp_servers);
        let _ = waiter.send(Err(ProviderError::Process(detail)));
    } else {
        let _ = waiter.send(Ok(resp.clone()));
    }
}

pub(super) async fn reject_control_request(channel: &Arc<NdjsonChannel>, msg: &Value) {
    if let Some(parsed) = parse_control_approval(msg) {
        let reply = build_permission_response(
            &parsed.request_id,
            ApprovalDecision::Deny,
            &parsed.input,
            true,
        );
        let _ = channel.send(&reply).await;
    } else if let Some(rid) = msg.get("request_id").and_then(Value::as_str) {
        let _ = channel
            .send(&build_control_error(rid, "客户端未实现该控制请求"))
            .await;
    }
}

async fn active_control_turn(state: &ClaudeState, conn_gen: u64) -> Option<u64> {
    let sent_turn = *state.sent_turn.lock().await;
    state
        .flags
        .current_and_cancelled_for_conn(conn_gen)
        .filter(|(g, cancelled)| sent_turn == *g && !cancelled && !state.flags.is_stopped())
        .map(|(g, _)| g)
}

fn is_turn_active_for_conn(state: &ClaudeState, conn_gen: u64, turn_gen: u64) -> bool {
    state
        .flags
        .current_and_cancelled_for_conn(conn_gen)
        .is_some_and(|(g, cancelled)| g == turn_gen && !cancelled)
        && !state.flags.is_stopped()
}

pub(super) async fn handle_control_request(
    state: &ClaudeState,
    channel: &Arc<NdjsonChannel>,
    conn_gen: u64,
    msg: &Value,
) {
    let Some(turn_gen) = active_control_turn(state, conn_gen).await else {
        reject_control_request(channel, msg).await;
        return;
    };
    if let Some(parsed_q) = parse_control_question(msg) {
        let pending = PendingQuestion {
            channel: Arc::clone(channel),
            request_id: parsed_q.request_id,
            question_keys: parsed_q.parsed.keys,
            input: parsed_q.input,
        };
        let Some(question_id) = state
            .questions
            .insert_if(
                || is_turn_active_for_conn(state, conn_gen, turn_gen),
                pending,
            )
            .await
        else {
            reject_control_request(channel, msg).await;
            return;
        };
        let _ = state.events.send(DriverEvent::QuestionRequested {
            question_id,
            items: parsed_q.parsed.items,
            deferred: false,
        });
        return;
    }
    let Some(parsed) = parse_control_approval(msg) else {
        reject_control_request(channel, msg).await;
        return;
    };
    if *state.permission.lock().await == PermissionMode::Auto {
        if !is_turn_active_for_conn(state, conn_gen, turn_gen) {
            reject_control_request(channel, msg).await;
            return;
        }
        let reply = build_permission_response(
            &parsed.request_id,
            ApprovalDecision::Allow,
            &parsed.input,
            false,
        );
        let _ = channel.send(&reply).await;
        return;
    }
    let pending = PendingApproval {
        channel: Arc::clone(channel),
        request_id: parsed.request_id,
        input: parsed.input,
    };
    let Some(approval_id) = state
        .approvals
        .insert_if(
            || is_turn_active_for_conn(state, conn_gen, turn_gen),
            pending,
        )
        .await
    else {
        reject_control_request(channel, msg).await;
        return;
    };
    let _ = state.events.send(DriverEvent::ApprovalRequested {
        approval_id,
        tool_name: parsed.tool_name,
        summary: parsed.summary,
        detail: parsed.detail,
    });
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
        assert_eq!(parsed_q.parsed.items.len(), 1);
        assert_eq!(parsed_q.parsed.items[0].prompt, "选择方案？");
        assert_eq!(parsed_q.parsed.items[0].options.len(), 2);
    }
}
