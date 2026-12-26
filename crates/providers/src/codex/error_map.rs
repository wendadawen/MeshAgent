//! Codex 结构化错误归类：解析 `codexErrorInfo` 与内嵌 JSON 错误，识别限流、断网与坏历史自愈。

use mesh_protocol::ErrorCode;
use serde_json::Value;

use crate::json_util::{find_json_object, str_field};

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
    let err = turn.get("error").filter(|v| match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Object(m) => !m.is_empty(),
        Value::Array(a) => !a.is_empty(),
        _ => true,
    });
    match turn.get("status") {
        None => (false, false, Some(classify_missing_status(err))),
        Some(Value::String(s)) if s.trim() == "completed" && err.is_none() => (true, false, None),
        Some(Value::String(s)) if matches!(s.trim(), "interrupted" | "cancelled") => {
            (false, true, None)
        }
        _ => (false, false, err.map(classify_codex_error)),
    }
}

fn classify_missing_status(err: Option<&Value>) -> ClassifiedCodexError {
    match err {
        Some(e) => classify_codex_error(e),
        None => ClassifiedCodexError {
            code: ErrorCode::TurnFailed,
            detail: "Codex turn/completed 响应缺少有效的 status 字段".to_string(),
            reset_thread: false,
        },
    }
}

/// 解析非重试的 `error` 通知；仅在存在非空错误对象或消息时返回结构化归类结果。
pub(crate) fn parse_error_notification(params: &Value) -> Option<ClassifiedCodexError> {
    let will_retry = params
        .get("willRetry")
        .or_else(|| params.get("will_retry"))
        .and_then(Value::as_bool)
        == Some(true);
    if will_retry {
        return None;
    }
    let err = params.get("error").filter(|v| !v.is_null())?;
    Some(classify_codex_error(err))
}

/// 将 Codex 错误对象（`turn.error` / `error` 通知 / 远端 RPC 拒绝）归类为标准 `ErrorCode`。
pub(crate) fn classify_codex_error(error: &Value) -> ClassifiedCodexError {
    let raw_message = ["message", "additionalDetails"]
        .into_iter()
        .find_map(|key| {
            str_field(error, key)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| error.as_str().map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_string();

    let additional = str_field(error, "additionalDetails")
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let info = error.get("codexErrorInfo");
    let info_code = info.and_then(extract_codex_error_code);
    let http_status = info
        .and_then(extract_http_status)
        .or_else(|| error.get("httpStatusCode").and_then(Value::as_u64));

    let nested_code = extract_nested_code(error)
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
    let parse_status = |v: &Value| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
    };
    let pick_status = |val: &Value| {
        ["httpStatusCode", "http_status_code", "statusCode"]
            .into_iter()
            .find_map(|key| val.get(key).and_then(parse_status))
    };
    pick_status(info).or_else(|| obj.values().find_map(pick_status))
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
    let mut found = None;
    let _ = find_json_object(text, |parsed| {
        if let Some(code) = extract_nested_code(parsed) {
            found = Some(code);
            return true;
        }
        false
    });
    found
}

/// 坏线程/加密历史错误消息单一真源（供 `error_map.rs` 与 `conn.rs` 共享）。
pub(super) fn is_corrupted_history_message(lower_msg: &str) -> bool {
    lower_msg.contains("invalid_encrypted_content")
        || lower_msg.contains("invalid encrypted content")
        || lower_msg.contains("invalidencryptedcontent")
        || lower_msg.contains("decrypt encrypted content")
        || lower_msg.contains("corrupted encrypted content")
        || lower_msg.contains("corruptedthreadhistory")
        || lower_msg.contains("corrupted thread")
        || lower_msg.contains("corrupt thread")
        || lower_msg.contains("no rollout found")
        || lower_msg.contains("no_rollout_found")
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
        || is_corrupted_history_message(lower_msg)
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
            c.to_ascii_lowercase().as_str(),
            "usagelimitexceeded"
                | "ratelimitexceeded"
                | "toomanyrequests"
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
        || lower_msg.contains("usage_limit_exceeded")
        || lower_msg.contains("rate_limit_exceeded")
        || lower_msg.contains("too many requests")
        || lower_msg.contains("rate limit exceeded")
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
            c.to_ascii_lowercase().as_str(),
            "httpconnectionfailed"
                | "responsestreamdisconnected"
                | "responsestreamconnectionfailed"
                | "unauthorized"
                | "connectionfailed"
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
