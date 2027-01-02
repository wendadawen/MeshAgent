//! 回合失败能否自动继续的唯一判定：只认明确的上游临时故障，分不清的一律不继续。

use std::time::Duration;

use mesh_protocol::{ErrorCode, ErrorPayload};

use crate::json_util::contains_http_status_token;

/// 上游要求等得比这更久时按额度用尽处理，交给用户。
const MAX_UPSTREAM_WAIT_SECS: f64 = 3600.0;

/// 命中任一条即不自动继续：拒答、需要用户开新回合、模型或登录问题、额度用尽、上下文超长。
const NEVER: &[&str] = &[
    "refusal",
    "refused this request",
    "usage policy",
    "do not retry",
    "永久停止",
    "continuation blocked",
    "start a new user turn",
    "unknown model",
    "model_not_found",
    "unauthorized",
    "forbidden",
    "authentication",
    "oauth",
    "api key",
    "api_key",
    "log in",
    "login",
    "认证",
    "登录",
    "usage limit",
    "usage_limit",
    "usagelimit",
    "hit your",
    "-hour limit",
    "weekly limit",
    "resets at",
    "· resets",
    "∙ resets",
    "quota",
    "insufficient",
    "billing",
    "credit balance",
    "额度",
    "余额",
    "prompt is too long",
    "prompt_too_long",
    "context window",
    "context_length",
    "context length",
    "上下文",
];

const TRANSIENT: &[&str] = &[
    "负载过高",
    "过载",
    "overloaded",
    "rate limit",
    "rate_limit",
    "too many requests",
    "internal server error",
    "bad gateway",
    "service unavailable",
    "gateway timeout",
    "timed out",
    "request timeout",
    "read timeout",
    "connect timeout",
    "connection timeout",
    "timeout exceeded",
    "idle timeout",
    "premature close",
    "断流",
    "pre-commit deadline",
    "deadline exceeded",
    "etimedout",
    "econnreset",
    "econnrefused",
    "connection error",
    "connection reset",
    "connection refused",
    "connection closed",
    "connectionfailed",
    "broken pipe",
    "socket hang up",
    "fetch failed",
    "network error",
    "network is unreachable",
    "unexpected eof",
    "stream error",
    "stream closed",
    "stream disconnected",
    "responsestreamdisconnected",
    "response_stream_disconnected",
    "proxy_error",
];

const TRANSIENT_STATUS: &[&str] = &[
    "408", "429", "500", "502", "503", "504", "520", "521", "522", "523", "524", "529",
];

/// 上游临时故障。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transient {
    /// 上游明确给出的等待时间。
    pub wait: Option<Duration>,
}

/// 判断失败回合能否自动继续。
pub fn transient_failure(error: &ErrorPayload) -> Option<Transient> {
    if !matches!(
        error.code,
        ErrorCode::RateLimited | ErrorCode::AgentConnection | ErrorCode::TurnFailed
    ) {
        return None;
    }
    let lower = error.detail.to_ascii_lowercase();
    let has_status = |codes: &[&str]| {
        codes
            .iter()
            .any(|code| contains_http_status_token(&lower, code))
    };
    if NEVER.iter().any(|m| lower.contains(m)) || has_status(&["401", "403"]) {
        return None;
    }
    if !TRANSIENT.iter().any(|m| lower.contains(m)) && !has_status(TRANSIENT_STATUS) {
        return None;
    }
    match upstream_wait(&lower) {
        Some(secs) if secs > MAX_UPSTREAM_WAIT_SECS => None,
        secs => Some(Transient {
            wait: secs.map(|s| Duration::from_secs(s.ceil().max(1.0) as u64)),
        }),
    }
}

/// 解析 `retry after 30`、`"retry_after": 30`、`try again in 2m`、`30 秒后` 一类等待时间（秒）。
fn upstream_wait(lower: &str) -> Option<f64> {
    let marked = [
        "retry after",
        "retry-after",
        "retry_after",
        "try again in",
        "retry in",
    ]
    .iter()
    .find_map(|marker| {
        let rest = &lower[lower.find(marker)? + marker.len()..];
        let rest = rest.trim_start_matches([' ', ':', '=', '"', '\'']);
        let end = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        let value: f64 = rest[..end].trim_end_matches('.').parse().ok()?;
        let unit: String = rest[end..]
            .trim_start()
            .chars()
            .take_while(char::is_ascii_alphabetic)
            .collect();
        Some(match unit.as_str() {
            "ms" => value / 1000.0,
            "m" | "min" | "mins" | "minute" | "minutes" => value * 60.0,
            "h" | "hour" | "hours" => value * 3600.0,
            _ => value,
        })
    });
    marked.or_else(|| {
        let head = lower[..lower.find("秒后")?].trim_end();
        let start = head.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        head[start..].parse().ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ErrorCode::{AgentConnection, AgentExited, ProviderUnavailable, RateLimited, TurnFailed};

    #[test]
    fn real_errors_decide_auto_continue() {
        let resume = [
            (RateLimited, "API Error: 号池负载过高，稍后再试"),
            (
                TurnFailed,
                "API Error: upstream pre-commit deadline (120000ms) exceeded",
            ),
            (
                TurnFailed,
                "Request timed out. If the API is slow to answer, set API_TIMEOUT_MS",
            ),
            (
                AgentConnection,
                "Claude API 服务异常 (HTTP 500)，请稍后重试。",
            ),
            (TurnFailed, "unexpected status 503 Service Unavailable"),
            (AgentConnection, "API Error: 529 overloaded_error"),
            (TurnFailed, "API Error: read ECONNRESET"),
            (
                AgentConnection,
                "stream disconnected before completion: stream closed",
            ),
            (RateLimited, "HTTP 429: Too Many Requests"),
            (TurnFailed, "API Error: Connection error."),
            (
                TurnFailed,
                "API Error: Stream idle timeout - partial response received",
            ),
        ];
        for (code, detail) in resume {
            assert!(
                transient_failure(&ErrorPayload::new(code, detail)).is_some(),
                "应自动继续：{detail}"
            );
        }
        let stop = [
            (
                TurnFailed,
                "Request blocked by the refusal guard: 同一请求多次被拒，已永久停止转发",
            ),
            (
                TurnFailed,
                "Anthropic refused this request under its usage policy. Do not retry this request.",
            ),
            (
                TurnFailed,
                "tool continuation blocked after timeout, start a new user turn",
            ),
            (
                TurnFailed,
                "API Error: 此会话触发上游策略违规（Unable to Respond），已封锁当前会话，请开启新会话。",
            ),
            (TurnFailed, "Unknown model: claude-foo"),
            (TurnFailed, "模型拒绝响应本次请求（refusal）"),
            (
                AgentConnection,
                "Claude 认证或权限校验失败 (HTTP 401)，请检查登录状态。",
            ),
            (AgentConnection, "API Error: 403 forbidden"),
            (RateLimited, "Claude AI usage limit reached|1765000000"),
            (RateLimited, "You've hit your limit · resets 3pm"),
            (RateLimited, "429 insufficient_quota"),
            (TurnFailed, "prompt is too long: 210000 tokens > 200000"),
            (
                TurnFailed,
                "上下文已超出模型窗口限制，请执行 /compact 或新建会话。",
            ),
            (TurnFailed, "本轮执行失败"),
            (TurnFailed, "panic at line 500 bytes"),
            (AgentExited, "connection reset"),
            (ProviderUnavailable, "request timed out"),
        ];
        for (code, detail) in stop {
            assert_eq!(
                transient_failure(&ErrorPayload::new(code, detail)),
                None,
                "不应自动继续：{detail}"
            );
        }
    }

    #[test]
    fn upstream_wait_wins_and_overlong_wait_stops() {
        let wait = |detail: &str| {
            transient_failure(&ErrorPayload::new(RateLimited, detail))
                .map(|t| t.wait.map(|d| d.as_secs()))
        };
        assert_eq!(wait("rate limit, retry after 45 seconds"), Some(Some(45)));
        assert_eq!(
            wait(r#"API Error: 429 {"type":"rate_limit_error","retry_after":12}"#),
            Some(Some(12))
        );
        assert_eq!(
            wait("Rate limit reached, try again in 1.5s."),
            Some(Some(2))
        );
        assert_eq!(wait("rate limit: try again in 2m"), Some(Some(120)));
        assert_eq!(wait("负载过高，请 20 秒后重试"), Some(Some(20)));
        assert_eq!(wait("overloaded"), Some(None));
        assert_eq!(wait("rate limit, try again in 5 hours"), None);
    }
}
