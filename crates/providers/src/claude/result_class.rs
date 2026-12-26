//! Claude Code `result` 终态分类：拦截 `subtype: "success"` 下的伪成功错误、限流与打断。

use mesh_protocol::ErrorCode;
use serde_json::Value;

use crate::json_util::str_field;

/// 单个 `result` 事件的结构化分类结论。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ResultClassification {
    pub is_error: bool,
    pub interrupted: bool,
    pub error_code: Option<ErrorCode>,
    pub message: Option<String>,
}

/// 统一将 bool / 字符串 `"true"` / 非零有限数值识别为真值，避免畸形 `is_error` 绕过失败判定（V50-076）。
pub(super) fn value_is_truthy(val: Option<&Value>) -> bool {
    match val {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
        }
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v.is_finite() && v != 0.0),
        _ => false,
    }
}

fn parse_status_code(val: &Value) -> Option<u64> {
    if let Some(u) = val.as_u64() {
        return Some(u);
    }
    if let Some(f) = val.as_f64()
        && f.is_finite()
        && f.fract() == 0.0
        && f >= 0.0
        && f <= u64::MAX as f64
    {
        return Some(f as u64);
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if let Ok(u) = trimmed.parse::<u64>() {
            return Some(u);
        }
        if let Ok(f) = trimmed.parse::<f64>()
            && f.is_finite()
            && f.fract() == 0.0
            && f >= 0.0
            && f <= u64::MAX as f64
        {
            return Some(f as u64);
        }
    }
    None
}

fn is_placeholder_ok_text(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "ok" | "okay" | "success" | "succeeded" | "done" | "true" | "none" | "null"
    )
}

/// 过滤 Claude CLI 内部 `[ede_diagnostic]` 遥测前缀条目，兼容字符串与对象/其他非空条目（V50-076）。
pub(super) fn extract_user_facing_errors(msg: &Value) -> Option<String> {
    let arr = msg.get("errors")?.as_array()?;
    let joined = arr
        .iter()
        .filter_map(|item| match item {
            Value::String(s) => {
                let t = s.trim();
                (!t.is_empty() && !t.starts_with("[ede_diagnostic]")).then(|| t.to_owned())
            }
            Value::Object(map) => {
                let extracted = ["message", "error", "detail", "text"]
                    .into_iter()
                    .find_map(|k| map.get(k).and_then(Value::as_str).map(str::trim))
                    .filter(|s| !s.is_empty() && !s.starts_with("[ede_diagnostic]"))
                    .map(str::to_owned);
                extracted.or_else(|| (!map.is_empty()).then(|| item.to_string()))
            }
            Value::Null => None,
            other => Some(other.to_string()),
        })
        .collect::<Vec<_>>()
        .join("；");
    (!joined.is_empty()).then_some(joined)
}

fn is_rate_limit_text(lower: &str) -> bool {
    [
        "http 429",
        "status 429",
        "status: 429",
        "error 429",
        "(429)",
        "code 429",
        "rate limit",
        "rate_limit",
        "too many requests",
        "usage limit",
        "limit reached",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn is_connection_text(lower: &str) -> bool {
    [
        "stream error",
        "unexpected eof",
        "connection closed",
        "connection reset",
        "proxy_error",
        "network error",
        "overloaded",
        "529",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// 按错误文案细分为 `RateLimited`、`AgentConnection` 或 `TurnFailed`。
pub(super) fn classify_error_code(detail: &str) -> ErrorCode {
    let lower = detail.to_ascii_lowercase();
    if is_rate_limit_text(&lower) {
        return ErrorCode::RateLimited;
    }
    if lower.starts_with("api error:") && is_connection_text(&lower)
        || lower.contains("overloaded_error")
        || lower.contains("status 529")
    {
        return ErrorCode::AgentConnection;
    }
    ErrorCode::TurnFailed
}

fn with_failure_hint(default_msg: &str, hint: Option<&str>) -> String {
    match hint.map(str::trim).filter(|s| !s.is_empty()) {
        Some(detail) if detail != default_msg => format!("{default_msg}（{detail}）"),
        _ => default_msg.to_owned(),
    }
}

/// 完整解析 `result` 终态：识别 `api_error_status`、`terminal_reason`、`is_error` 与 `subtype`。
pub(super) fn classify_result(msg: &Value) -> ResultClassification {
    let terminal_reason = str_field(msg, "terminal_reason").unwrap_or("").trim();
    if matches!(terminal_reason, "aborted_tools" | "aborted_streaming") {
        return ResultClassification {
            is_error: false,
            interrupted: true,
            error_code: None,
            message: None,
        };
    }

    let result_text = str_field(msg, "result")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let user_errors = extract_user_facing_errors(msg);
    let has_user_errors = user_errors.is_some();
    let meaningful_result = result_text
        .as_deref()
        .filter(|s| !is_placeholder_ok_text(s))
        .map(str::to_owned);
    let failure_hint = user_errors.clone().or_else(|| result_text.clone());

    let api_status = msg.get("api_error_status").and_then(parse_status_code);
    if let Some(status) = api_status
        && status >= 400
    {
        let (code, fallback) = match status {
            429 => (
                ErrorCode::RateLimited,
                "请求过于频繁或已触发速率限制 (HTTP 429)，请稍后重试。".to_owned(),
            ),
            401 | 403 => (
                ErrorCode::AgentConnection,
                format!("Claude 认证或权限校验失败 (HTTP {status})，请检查登录状态。"),
            ),
            529 => (
                ErrorCode::AgentConnection,
                "Claude 上游服务过载 (HTTP 529)，请稍后重试。".to_owned(),
            ),
            500.. => (
                ErrorCode::AgentConnection,
                format!("Claude API 服务异常 (HTTP {status})，请稍后重试。"),
            ),
            _ => (
                ErrorCode::TurnFailed,
                format!("Claude API 请求失败 (HTTP {status})。"),
            ),
        };
        // 避免无意义的 `result: "ok"` 覆盖 HTTP 4xx/5xx 默认错误说明（V50-077）。
        let message = user_errors.or(meaningful_result).unwrap_or(fallback);
        return ResultClassification {
            is_error: true,
            interrupted: false,
            error_code: Some(code),
            message: Some(message),
        };
    }

    let hint_ref = failure_hint.as_deref();
    let terminal_err = match terminal_reason {
        "prompt_too_long" => Some((
            ErrorCode::TurnFailed,
            with_failure_hint(
                "上下文已超出模型窗口限制，请执行 /compact 或新建会话。",
                hint_ref,
            ),
        )),
        "blocking_limit" => {
            if let Some(ref hint) = failure_hint
                && is_rate_limit_text(&hint.to_ascii_lowercase())
            {
                Some((ErrorCode::RateLimited, hint.clone()))
            } else {
                Some((
                    ErrorCode::TurnFailed,
                    with_failure_hint(
                        "上下文已触及阻塞上限，请执行 /compact 或新建会话。",
                        hint_ref,
                    ),
                ))
            }
        }
        "rapid_refill_breaker" => Some((
            ErrorCode::TurnFailed,
            with_failure_hint(
                "压缩后上下文增长过快，已中止本轮，请新建会话或精简输入。",
                hint_ref,
            ),
        )),
        "budget_exhausted" => Some((
            ErrorCode::TurnFailed,
            with_failure_hint("本轮 token 预算已耗尽。", hint_ref),
        )),
        "malformed_tool_use_exhausted" => Some((
            ErrorCode::TurnFailed,
            with_failure_hint("模型连续生成无效工具调用，已中止本轮。", hint_ref),
        )),
        "structured_output_retry_exhausted" => Some((
            ErrorCode::TurnFailed,
            with_failure_hint("无法生成符合要求的结构化输出。", hint_ref),
        )),
        "tool_deferred_unavailable" => Some((
            ErrorCode::TurnFailed,
            with_failure_hint("延迟工具已不可用，无法继续执行。", hint_ref),
        )),
        "turn_setup_failed" => Some((
            ErrorCode::TurnFailed,
            with_failure_hint("本轮初始化失败。", hint_ref),
        )),
        "image_error" => Some((
            ErrorCode::TurnFailed,
            with_failure_hint("会话中的图片无法处理。", hint_ref),
        )),
        "model_error" => Some((
            ErrorCode::TurnFailed,
            failure_hint
                .clone()
                .unwrap_or_else(|| "模型返回错误。".into()),
        )),
        "api_error" => {
            let text = failure_hint
                .clone()
                .unwrap_or_else(|| "连续 API 错误，已中止本轮。".into());
            Some((classify_error_code(&text), text))
        }
        _ => None,
    };
    if let Some((code, message)) = terminal_err {
        return ResultClassification {
            is_error: true,
            interrupted: false,
            error_code: Some(code),
            message: Some(message),
        };
    }

    // 白名单判定成功态：未知失败 subtype（如 "failed"）、字符串/布尔 is_error 或非空 errors 数组一律视为失败。
    let subtype = str_field(msg, "subtype").map(str::trim).unwrap_or("");
    let is_err = value_is_truthy(msg.get("is_error"))
        || (!subtype.is_empty() && subtype != "success")
        || has_user_errors;
    if is_err {
        let code = failure_hint
            .as_deref()
            .map(classify_error_code)
            .unwrap_or(ErrorCode::TurnFailed);
        return ResultClassification {
            is_error: true,
            interrupted: false,
            error_code: Some(code),
            message: failure_hint,
        };
    }

    ResultClassification {
        is_error: false,
        interrupted: false,
        error_code: None,
        message: result_text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_429_number_is_not_misclassified_as_rate_limited() {
        assert_eq!(
            classify_error_code("panic at line 429 in main.rs"),
            ErrorCode::TurnFailed
        );
        assert_eq!(
            classify_error_code("HTTP 429: too many requests"),
            ErrorCode::RateLimited
        );
        assert_eq!(
            classify_error_code("API returned status 429"),
            ErrorCode::RateLimited
        );
    }

    #[test]
    fn classifies_4xx_status_prefers_structured_errors_and_preserves_hint() {
        let auth_fail = serde_json::json!({
            "type": "result",
            "subtype": "success",
            "api_error_status": 401,
            "result": "fallback",
            "errors": ["[ede_diagnostic] trace=1", "OAuth token expired"]
        });
        let cls_401 = classify_result(&auth_fail);
        assert!(cls_401.is_error);
        assert_eq!(cls_401.error_code, Some(ErrorCode::AgentConnection));
        assert_eq!(cls_401.message.as_deref(), Some("OAuth token expired"));

        let bad_req = serde_json::json!({
            "type": "result",
            "subtype": "success",
            "api_error_status": 400
        });
        let cls_400 = classify_result(&bad_req);
        assert!(cls_400.is_error);
        assert_eq!(cls_400.error_code, Some(ErrorCode::TurnFailed));
        assert!(cls_400.message.unwrap_or_default().contains("400"));

        let img_err = serde_json::json!({
            "type": "result",
            "subtype": "success",
            "terminal_reason": "image_error",
            "errors": ["unsupported format"]
        });
        let cls_img = classify_result(&img_err);
        assert!(cls_img.is_error);
        let msg = cls_img.message.unwrap_or_default();
        assert!(msg.contains("图片无法处理") && msg.contains("unsupported format"));
    }
}
