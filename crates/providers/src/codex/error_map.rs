//! Codex 结构化错误归类：解析 `codexErrorInfo` 与内嵌 JSON 错误，识别限流、断网与坏历史自愈。

use mesh_protocol::ErrorCode;
use serde_json::Value;

use crate::json_util::str_field;

/// 结构化归类后的 Codex 错误结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClassifiedCodexError {
    pub code: ErrorCode,
    pub detail: String,
    /// 为 `true` 表示服务端线程历史/加密内容损坏，需清空 `thread_id` 并触发 `SessionReset`。
    pub reset_thread: bool,
}

/// 解析 `turn/completed` 通知并完成结构化错误归类。
/// 返回 `(ok, interrupted, Option<ClassifiedCodexError>)`。
pub(crate) fn parse_turn_completed_classified(
    params: &Value,
) -> (bool, bool, Option<ClassifiedCodexError>) {
    let turn = params.get("turn").unwrap_or(params);
    let status = str_field(turn, "status").unwrap_or("completed");
    match status {
        "completed" => (true, false, None),
        "interrupted" | "cancelled" => (false, true, None),
        _ => {
            let err = turn.get("error");
            let classified = err.map(|e| classify_codex_error(Some(e), None));
            (false, false, classified)
        }
    }
}

/// 解析非重试的 `error` 通知；仅在存在错误对象或消息时返回结构化归类结果。
pub(crate) fn parse_error_notification(params: &Value) -> Option<ClassifiedCodexError> {
    let will_retry = params
        .get("willRetry")
        .or_else(|| params.get("will_retry"))
        .and_then(Value::as_bool)
        == Some(true);
    if will_retry {
        return None;
    }
    let err = params.get("error")?;
    Some(classify_codex_error(Some(err), None))
}

/// 将 Codex 错误对象（`turn.error` / `error` 通知载荷）归类为标准 `ErrorCode`。
pub(crate) fn classify_codex_error(
    error: Option<&Value>,
    fallback_message: Option<&str>,
) -> ClassifiedCodexError {
    let raw_message = error
        .and_then(|e| {
            str_field(e, "message")
                .or_else(|| str_field(e, "additionalDetails"))
                .or_else(|| e.as_str())
        })
        .or(fallback_message)
        .unwrap_or("")
        .trim()
        .to_string();

    let additional = error
        .and_then(|e| str_field(e, "additionalDetails"))
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let info = error.and_then(|e| e.get("codexErrorInfo"));
    let info_code = info.and_then(extract_codex_error_code);
    let http_status = info
        .and_then(extract_http_status)
        .or_else(|| error.and_then(|e| e.get("httpStatusCode").and_then(Value::as_u64)));

    let nested_code = error
        .and_then(extract_nested_code)
        .or_else(|| extract_json_code_from_str(&raw_message))
        .or_else(|| additional.and_then(extract_json_code_from_str));

    let combined_lower = match additional {
        Some(extra) if !raw_message.contains(extra) => {
            format!("{raw_message}\n{extra}").to_ascii_lowercase()
        }
        _ => raw_message.to_ascii_lowercase(),
    };

    if is_corrupted_history(info_code, nested_code.as_deref(), &combined_lower) {
        let detail = if raw_message.is_empty() {
            "Codex 会话加密历史校验失败，已重置线程以便下轮自动重建".to_string()
        } else {
            format!("Codex 会话历史已损坏，已重置线程以便下轮自动重建：{raw_message}")
        };
        return ClassifiedCodexError {
            code: ErrorCode::TurnFailed,
            detail,
            reset_thread: true,
        };
    }

    if is_rate_limited(
        info_code,
        nested_code.as_deref(),
        http_status,
        &combined_lower,
    ) {
        let detail = if raw_message.is_empty() {
            "Codex 触发频率或额度限制".to_string()
        } else {
            raw_message
        };
        return ClassifiedCodexError {
            code: ErrorCode::RateLimited,
            detail,
            reset_thread: false,
        };
    }

    if is_connection_error(
        info_code,
        nested_code.as_deref(),
        http_status,
        &combined_lower,
    ) {
        let detail = if raw_message.is_empty() {
            "Codex 连接中断或认证失败".to_string()
        } else {
            raw_message
        };
        return ClassifiedCodexError {
            code: ErrorCode::AgentConnection,
            detail,
            reset_thread: false,
        };
    }

    let detail = if raw_message.is_empty() {
        info_code
            .map(str::to_string)
            .or(nested_code)
            .unwrap_or_else(|| "Codex 轮次执行失败".to_string())
    } else {
        raw_message
    };
    ClassifiedCodexError {
        code: ErrorCode::TurnFailed,
        detail,
        reset_thread: false,
    }
}

/// 兼容字符串与单键对象两种 `codexErrorInfo` 形态。
pub(crate) fn extract_codex_error_code(info: &Value) -> Option<&str> {
    if let Some(s) = info.as_str() {
        return (!s.trim().is_empty()).then_some(s.trim());
    }
    info.as_object()
        .and_then(|map| map.keys().next())
        .map(String::as_str)
        .filter(|s| !s.is_empty())
}

fn extract_http_status(info: &Value) -> Option<u64> {
    let obj = info.as_object()?;
    let inner = obj.values().next()?;
    inner
        .get("httpStatusCode")
        .or_else(|| inner.get("http_status_code"))
        .or_else(|| inner.get("statusCode"))
        .and_then(Value::as_u64)
}

fn extract_nested_code(error: &Value) -> Option<String> {
    if let Some(code) = str_field(error, "code").filter(|s| !s.is_empty()) {
        return Some(code.to_string());
    }
    if let Some(inner) = error.get("error")
        && let Some(code) = str_field(inner, "code").filter(|s| !s.is_empty())
    {
        return Some(code.to_string());
    }
    None
}

fn extract_json_code_from_str(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    extract_nested_code(&parsed)
}

fn is_corrupted_history(
    info_code: Option<&str>,
    nested_code: Option<&str>,
    lower_msg: &str,
) -> bool {
    let code_match = |c: &str| {
        let lower = c.to_ascii_lowercase();
        lower == "invalid_encrypted_content"
            || lower == "invalidencryptedcontent"
            || lower == "corruptedthreadhistory"
    };
    info_code.is_some_and(code_match)
        || nested_code.is_some_and(code_match)
        || lower_msg.contains("invalid_encrypted_content")
        || lower_msg.contains("invalid encrypted content")
        || lower_msg.contains("decrypt encrypted content")
        || lower_msg.contains("corrupted encrypted content")
        || lower_msg.contains("corrupted thread")
        || lower_msg.contains("corrupt thread")
}

fn is_rate_limited(
    info_code: Option<&str>,
    nested_code: Option<&str>,
    http_status: Option<u64>,
    lower_msg: &str,
) -> bool {
    if http_status == Some(429) {
        return true;
    }
    let code_match = |c: &str| {
        matches!(
            c,
            "usageLimitExceeded"
                | "rateLimitExceeded"
                | "tooManyRequests"
                | "usage_limit_exceeded"
                | "rate_limit_exceeded"
                | "too_many_requests"
                | "subscription_sharing_usage_limit_exceeded"
                | "subscription_sharing_workplace_individual_usage_limit_exceeded"
        )
    };
    info_code.is_some_and(code_match)
        || nested_code.is_some_and(code_match)
        || lower_msg.contains("has reached their subscription sharing usage limit")
}

fn is_connection_error(
    info_code: Option<&str>,
    nested_code: Option<&str>,
    http_status: Option<u64>,
    lower_msg: &str,
) -> bool {
    if http_status == Some(401) {
        return true;
    }
    let code_match = |c: &str| {
        matches!(
            c,
            "httpConnectionFailed"
                | "responseStreamDisconnected"
                | "responseStreamConnectionFailed"
                | "unauthorized"
                | "connectionFailed"
                | "http_connection_failed"
                | "response_stream_disconnected"
                | "response_stream_connection_failed"
        )
    };
    if info_code.is_some_and(code_match) || nested_code.is_some_and(code_match) {
        return true;
    }
    lower_msg.contains("connection reset")
        || lower_msg.contains("connection refused")
        || lower_msg.contains("stream disconnected")
        || lower_msg.contains("network is unreachable")
}
