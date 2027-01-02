//! Claude Code 双向控制协议（`control_request` / `control_response`）与输入编码。

use crate::json_util::str_field;
use mesh_protocol::{
    ApprovalDecision, ClaudeCacheTtlConfig, ErrorCode, ErrorPayload, ExternalMcpServer,
};
use serde_json::{Value, json};

use crate::claude::dynamic::build_launch_settings_json;
use crate::claude::map::summarize_input;
use crate::claude::result_class::classify_error_code;
use crate::process::{TOOL_PAYLOAD_GUARD_CHARS, truncate_chars};
use crate::question::{ParsedQuestionSet, parse_question_or_prompt, parse_structured_questions};
use crate::redact::redact_mcp_secrets;
use crate::traits::{ProviderError, TurnInput};

/// 常驻进程退出或握手期 `result`/`control_response` 帧报错前缀，`resume_session_missing` 据此识别会话缺失类失败。
pub(super) const EXIT_REASON_PREFIX: &str = "Claude 常驻进程";
pub(super) const RESULT_ERROR_PREFIX: &str = "Claude 续聊结果错误";
pub(super) const CONTROL_ERROR_PREFIX: &str = "Claude 控制指令错误";

/// 判定工具名是否属于交互提问工具（大小写不敏感，命中后绝不允许降级落入普通工具审批或 Auto 自动放行，V50-068）。
pub(crate) fn is_question_tool(tool_name: &str) -> bool {
    let trimmed = tool_name.trim();
    trimmed.eq_ignore_ascii_case("AskUserQuestion") || trimmed.eq_ignore_ascii_case("AskQuestion")
}

/// 解析反向 `control_request` / `can_use_tool` 的公共头部与输入负载。
pub(super) fn parse_can_use_tool_raw(msg: &Value) -> Option<(String, &str, Value)> {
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
    let tool_name = str_field(req, "tool_name").unwrap_or("");
    let input = req.get("input").cloned().unwrap_or_else(|| json!({}));
    Some((request_id, tool_name, input))
}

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

/// 构造 Claude `stream-json` 用户消息帧（支持纯文本或文本 + 图片块，最多 16 张）。
pub(crate) fn build_user_frame(input: &TurnInput) -> Value {
    let mut images = input.valid_images().peekable();
    if images.peek().is_none() {
        return json!({
            "type": "user",
            "message": { "role": "user", "content": input.text }
        });
    }
    let mut blocks = Vec::new();
    for (mime_type, data_base64) in images {
        blocks.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": mime_type,
                "data": data_base64,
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

/// 若反向 `can_use_tool` 属于 `AskUserQuestion`，提取提问文本与选项（兼容 `questions`、`prompt` 与顶层 `question`）。
pub(crate) fn parse_control_question(msg: &Value) -> Option<ParsedClaudeQuestion> {
    let (request_id, tool, input) = parse_can_use_tool_raw(msg)?;
    if !is_question_tool(tool) {
        return None;
    }
    let parsed = parse_question_or_prompt(&input, None).or_else(|| {
        input
            .get("question")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|_| parse_structured_questions(std::slice::from_ref(&input)))
    })?;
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
    values: Vec<(String, Vec<String>)>,
) -> Value {
    let mut updated = original_input.clone();
    if let Some(obj) = updated.as_object_mut() {
        let mut answers = serde_json::Map::new();
        for (key, value) in values {
            answers.insert(key, Value::String(value.join("、")));
        }
        obj.insert("answers".into(), Value::Object(answers));
    }
    build_permission_response(request_id, ApprovalDecision::Allow, &updated, false)
}

pub(crate) fn parse_control_approval(msg: &Value) -> Option<ParsedClaudeApproval> {
    let (request_id, raw_tool, input) = parse_can_use_tool_raw(msg)?;
    if is_question_tool(raw_tool) {
        return None;
    }
    let req = msg.get("request")?;
    let tool_name = Some(raw_tool.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("tool")
        .to_string();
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

/// 没有轮次能承接这条请求时的答复，不能说成是用户拒绝的。
pub(super) fn build_unhandled_response(request_id: &str) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": {
                "behavior": "deny",
                "message": "MeshAgent 当前没有进行中的对话来处理这条请求，操作没有执行。这不是用户拒绝的。",
                "interrupt": false,
            },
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
    let sanitized = crate::acp::map::sanitize_mcp_servers(servers);
    if sanitized.is_empty() {
        return None;
    }
    let mut map = serde_json::Map::new();
    for server in sanitized {
        let env: serde_json::Map<String, Value> = server
            .env
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        map.insert(
            server.name,
            json!({ "command": server.command, "args": server.args, "env": env }),
        );
    }
    serde_json::to_string(&json!({ "mcpServers": map })).ok()
}

/// 启动 Claude Code 常驻进程所需的命令行参数上下文。
#[derive(Default)]
pub(crate) struct ClaudeLaunchArgs<'a> {
    pub resume_id: Option<&'a str>,
    pub model: &'a str,
    pub effort: Option<&'a str>,
    pub mcp_config_path: Option<&'a str>,
    pub auto_compact_tokens: Option<&'a str>,
    pub cache_ttl: Option<ClaudeCacheTtlConfig>,
    pub system_prompt: Option<&'a str>,
    pub fast: bool,
    pub thinking: bool,
}

/// 校验传递给 Claude CLI 选项的标识符参数，拒绝 `-` 前缀、空白或控制字符防参数注入混淆。
pub(super) fn validate_cli_token(field: &str, raw: &str) -> Result<String, ProviderError> {
    let value = raw.trim();
    if value.starts_with('-') || value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ProviderError::InvalidInput(format!(
            "非法 Claude {field} 参数值"
        )));
    }
    Ok(value.to_string())
}

pub(crate) fn build_claude_args_with_options(
    opts: &ClaudeLaunchArgs<'_>,
) -> Result<Vec<String>, ProviderError> {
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
        // 显式关闭 Bash 沙箱，避免用户本机配置开启后与其余驱动行为不一致，并按需合并 fastMode / alwaysThinkingEnabled / Prompt Cache TTL。
        "--settings".to_string(),
        build_launch_settings_json(opts.fast, opts.thinking, opts.cache_ttl),
    ];
    if let Some(limit) = opts
        .auto_compact_tokens
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !limit.bytes().all(|b| b.is_ascii_digit())
            || limit.parse::<u64>().ok().is_none_or(|n| n == 0)
        {
            return Err(ProviderError::InvalidInput(
                "非法 Claude autocompact 参数值".into(),
            ));
        }
        args.push(format!("--autocompact={limit}"));
    }
    if let Some(id) = opts.resume_id.map(str::trim).filter(|id| !id.is_empty()) {
        let id = validate_cli_token("resume", id)?;
        args.push(format!("--resume={id}"));
    }
    let model = opts.model.trim();
    if !model.is_empty() && !model.eq_ignore_ascii_case("default") {
        let model = validate_cli_token("model", model)?;
        args.push(format!("--model={model}"));
    }
    if let Some(eff) = opts.effort.map(str::trim).filter(|e| !e.is_empty()) {
        let eff = validate_cli_token("effort", eff)?;
        args.push(format!("--effort={eff}"));
    }
    if let Some(mcp_path) = opts.mcp_config_path.filter(|p| !p.is_empty()) {
        if mcp_path.starts_with('-') || mcp_path.chars().any(char::is_control) {
            return Err(ProviderError::InvalidInput(
                "非法 Claude mcp-config 路径".into(),
            ));
        }
        args.push(format!("--mcp-config={mcp_path}"));
    }
    if let Some(prompt) = opts.system_prompt.map(str::trim).filter(|s| !s.is_empty()) {
        if prompt.contains('\0') {
            return Err(ProviderError::InvalidInput(
                "非法 Claude system_prompt 参数值".into(),
            ));
        }
        // 使用 `--flag=value` 单 argv 传递，避免以 `-` 开头的合法 Markdown 提示词被 CLI 误解析为选项。
        args.push(format!("--append-system-prompt={prompt}"));
    }
    Ok(args)
}

pub(crate) fn result_error_with_code(
    detail: &str,
    code: Option<ErrorCode>,
    mcp_servers: &[ExternalMcpServer],
) -> ErrorPayload {
    let code = code.unwrap_or_else(|| classify_error_code(detail));
    crate::session_kit::redacted_error(code, detail, mcp_servers)
}

pub(super) fn exit_reason(raw_stderr: &str, mcp_servers: &[ExternalMcpServer]) -> String {
    let stderr = redact_mcp_secrets(raw_stderr, mcp_servers);
    if stderr.is_empty() {
        format!("{EXIT_REASON_PREFIX}已退出")
    } else {
        format!("{EXIT_REASON_PREFIX}退出: {stderr}")
    }
}

/// 判定握手失败是否明确源于旧 `--resume` 会话缺失或历史 JSONL 损坏（V50-737 / V50-739）。
/// 超时、通道瞬断与启动 I/O 失败均不属于此类，必须保留原 `external_id` 上抛。
pub(super) fn resume_session_missing(err: &ProviderError) -> bool {
    let ProviderError::Process(detail) = err else {
        return false;
    };
    let has_prefix = detail.starts_with(EXIT_REASON_PREFIX)
        || detail.starts_with(RESULT_ERROR_PREFIX)
        || detail.starts_with(CONTROL_ERROR_PREFIX);
    if !has_prefix {
        return false;
    }
    crate::json_util::is_missing_or_corrupt_session_error(&detail.to_lowercase(), None)
}
