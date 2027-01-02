//! 各厂商 JSON 帧共用的薄取值函数；空白是否有语义由各协议的调用点决定。
use serde_json::Value;

pub(crate) fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}

/// 将工具调用 ID 归一为非碰撞字符串（区分字符串、数值与布尔；缺失/空白返回 `None`，V50-369）。
pub(crate) fn normalize_tool_id(raw: Option<&Value>) -> Option<String> {
    match raw {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Some(Value::Number(n)) => Some(format!("num:{n}")),
        Some(Value::Bool(b)) => Some(format!("bool:{b}")),
        _ => None,
    }
}

/// 工具结果兼容纯字符串和带 text 的内容块。
pub(crate) fn text_part(item: &Value) -> Option<&str> {
    str_field(item, "text")
        .or_else(|| item.as_str())
        .map(str::trim)
}

pub(crate) fn join_content_text<'a>(parts: impl Iterator<Item = &'a str>) -> Option<String> {
    let parts: Vec<_> = parts.filter(|text| !text.is_empty()).collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn estimate_number_bytes(n: &serde_json::Number) -> usize {
    if let Some(u) = n.as_u64() {
        if u == 0 {
            1
        } else {
            usize::try_from(u.ilog10()).unwrap_or(0).saturating_add(1)
        }
    } else if let Some(i) = n.as_i64() {
        // 负数额外计 1 字节 `-`，用 `unsigned_abs` 防 `i64::MIN` 溢出。
        usize::try_from(i.unsigned_abs().ilog10())
            .unwrap_or(0)
            .saturating_add(2)
    } else {
        // IEEE 754 `f64` 最长 JSON 序列化可达 24 字节（如 `-2.2250738585072014e-308`）。
        24
    }
}

/// 迭代估算 JSON 值的近似字节数（零递归，数字按十进制紧凑长度计，避免大数值数组被 8× 高估误断链）。
pub(crate) fn estimate_json_bytes(value: &Value) -> usize {
    let mut total = 0usize;
    let mut stack = vec![value];
    while let Some(cur) = stack.pop() {
        let delta = match cur {
            Value::Null => 4,
            Value::Bool(b) => {
                if *b {
                    4
                } else {
                    5
                }
            }
            Value::Number(n) => estimate_number_bytes(n),
            Value::String(s) => s.len().saturating_add(2),
            Value::Array(items) => {
                stack.extend(items.iter());
                items.len().saturating_add(2)
            }
            Value::Object(map) => {
                let mut keys = 2usize;
                for (k, v) in map {
                    keys = keys.saturating_add(k.len().saturating_add(4));
                    stack.push(v);
                }
                keys
            }
        };
        total = total.saturating_add(delta);
    }
    total
}

/// 在混杂非 JSON 前缀/噪音的文本中按 `O(N)` 单遍括号匹配提取首个满足谓词的 JSON 对象。
///
/// 通过栈匹配成对 `{...}`（仅在对象内识别字符串与转义，遇原始换行重置非 JSON 字符串）
/// 并在已成功解析的对象区间上直接跳过，彻底杜绝恶意重复未闭合 `{` 触发 `O(N²)` DoS。
pub(crate) fn find_json_object(
    text: &str,
    mut accept: impl FnMut(&Value) -> bool,
) -> Option<Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && val.is_object()
        && accept(&val)
    {
        return Some(val);
    }
    let bytes = trimmed.as_bytes();
    let mut stack: Vec<usize> = Vec::new();
    let mut close_for: Vec<(usize, usize)> = Vec::new();
    let mut in_str = false;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate() {
        if in_str {
            if b == b'\n' || b == b'\r' {
                // RFC 8259 禁止 JSON 字符串字面量出现未转义换行；命中说明前置噪音误入引号，立即重置。
                in_str = false;
                escaped = false;
                stack.clear();
            } else if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' if !stack.is_empty() => in_str = true,
            b'{' => stack.push(idx),
            b'}' => {
                if let Some(open) = stack.pop() {
                    close_for.push((open, idx));
                }
            }
            _ => {}
        }
    }
    // 优先按左端点升序尝试最外层成对区间；成功解析则整段跳过，且累计解析字节数有严格上界。
    close_for.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    let max_budget = trimmed.len().saturating_mul(2).max(64 * 1024);
    let mut used_budget = 0usize;
    let mut skip_until = 0usize;
    for (open, close) in close_for {
        if open < skip_until {
            continue;
        }
        let Some(slice) = trimmed.get(open..=close) else {
            continue;
        };
        if used_budget.saturating_add(slice.len()) > max_budget {
            break;
        }
        used_budget = used_budget.saturating_add(slice.len());
        if let Ok(val) = serde_json::from_str::<Value>(slice)
            && val.is_object()
        {
            skip_until = close.saturating_add(1);
            if accept(&val) {
                return Some(val);
            }
        }
    }
    None
}

/// 严格校验工具退出码（`exitCode` / `exit_code`）：仅缺失、`null` 或整数 `0` 视作成功；
/// 浮点、字符串非零、溢出、布尔、对象等畸形值一律判败。
pub(crate) fn parse_exit_code_ok(obj: Option<&Value>) -> bool {
    let Some(obj) = obj else {
        return true;
    };
    for key in ["exitCode", "exit_code"] {
        let Some(val) = obj.get(key) else {
            continue;
        };
        if val.is_null() {
            continue;
        }
        return match val {
            Value::Number(n) => n.as_i64() == Some(0) || n.as_u64() == Some(0),
            Value::String(s) => s.trim().parse::<i128>().ok() == Some(0),
            _ => false,
        };
    }
    true
}

/// 严格校验 MCP 错误标志（`isError` / `is_error`）：除缺失、`null`、`false`、`0`、`""` 外一律判错。
pub(crate) fn parse_is_error_flag(val: Option<&Value>) -> bool {
    let Some(val) = val else {
        return false;
    };
    if val.is_null() {
        return false;
    }
    match val {
        Value::Bool(b) => *b,
        Value::String(s) => !matches!(s.trim().to_ascii_lowercase().as_str(), "false" | "0" | ""),
        Value::Number(n) => n.as_i64() != Some(0) && n.as_u64() != Some(0),
        _ => true,
    }
}

pub(crate) fn contains_http_status_token(lower: &str, code: &str) -> bool {
    const CTX_WORDS: &[&str] = &[
        "http",
        "status",
        "statuscode",
        "status_code",
        "http_status",
        "http_status_code",
        "api_error_status",
        "code",
        "err",
        "err_code",
        "error",
        "error_code",
        "api",
        "response",
        "response_code",
        "response_status",
        "resp",
        "server",
        "upstream",
        "gateway",
        "proxy",
    ];
    const NON_HTTP_UNITS: &[&str] = &[
        "byte", "bytes", "b", "kb", "mb", "gb", "ms", "sec", "secs", "second", "seconds", "min",
        "mins", "line", "lines", "row", "rows", "col", "cols", "char", "chars", "item", "items",
        "token", "tokens",
    ];
    const STATUS_TAILS: &[&str] = &[
        "unauthorized",
        "forbidden",
        "request timeout",
        "too many requests",
        "rate limit",
        "internal server",
        "bad gateway",
        "service unavailable",
        "gateway timeout",
        "overloaded",
    ];
    let bytes = lower.as_bytes();
    let code_bytes = code.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find(code) {
        let start = from + rel;
        let end = start + code_bytes.len();
        from = end;
        // 拒绝字母数字紧贴前后缀（如 `v500`、`500ms`）。
        if (start > 0 && bytes[start - 1].is_ascii_alphanumeric())
            || (end < bytes.len() && bytes[end].is_ascii_alphanumeric())
        {
            continue;
        }
        let after_sep = lower[end..]
            .trim_start_matches(|c: char| c.is_ascii_whitespace() || matches!(c, '-' | '_'));
        let next_word = after_sep
            .split(|c: char| !c.is_ascii_alphanumeric())
            .next()
            .unwrap_or("");
        // 放行 `http-429-quota`、`status_503_unavailable`，但拒绝 `thr-529-408` 数字链与 `error 500 bytes` 单位后缀。
        let numeric_chain = matches!(bytes.get(end), Some(b'-' | b'_'))
            && !next_word.is_empty()
            && next_word.bytes().all(|b| b.is_ascii_digit());
        if numeric_chain || NON_HTTP_UNITS.contains(&next_word) {
            continue;
        }
        let prefix = lower[..start].trim_end_matches(|c: char| {
            c.is_ascii_whitespace()
                || matches!(c, ':' | '=' | '-' | '_' | '/' | '(' | '[' | '"' | '\'')
        });
        let mut back_words = prefix
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|w| !w.is_empty());
        let prev_word = back_words.next().unwrap_or("");
        let prev_prev = back_words.next().unwrap_or("");
        let prev_prev_prev = back_words.next().unwrap_or("");
        if prev_word == "code"
            && (matches!(prev_prev, "exit" | "return" | "exited")
                || (prev_prev == "with" && matches!(prev_prev_prev, "exit" | "return" | "exited")))
        {
            continue;
        }
        let has_http_version = [
            "http/1.1", "http/1.0", "http/2.0", "http/2", "http/3.0", "http/3",
        ]
        .iter()
        .any(|ver| {
            prefix.strip_suffix(ver).is_some_and(|before| {
                before.is_empty()
                    || !before
                        .as_bytes()
                        .last()
                        .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
        });
        if has_http_version || CTX_WORDS.contains(&prev_word) {
            return true;
        }
        // 无 HTTP/status 前缀时，仅当状态码紧跟语义明确的 HTTP 状态短语且左边界非连字符/标识符才放行。
        let left_sep_ok = start == 0
            || bytes[start - 1].is_ascii_whitespace()
            || matches!(bytes[start - 1], b'(' | b'[' | b':' | b'=' | b'"' | b'\'');
        let tail = lower[end..].trim_start_matches(|c: char| {
            c.is_ascii_whitespace() || matches!(c, ':' | '-' | '—' | '(')
        });
        if left_sep_ok && STATUS_TAILS.iter().any(|p| tail.starts_with(p)) {
            return true;
        }
    }
    false
}

/// 判断错误文本是否属于限流、鉴权、过载、超时或断流等瞬态/配置失败（绝不能销毁 `external_id` 重建会话）。
pub(crate) fn is_transient_or_auth_error(lower: &str) -> bool {
    [
        "401", "403", "408", "429", "500", "502", "503", "504", "520", "521", "522", "523", "524",
        "529",
    ]
    .iter()
    .any(|code| contains_http_status_token(lower, code))
        || [
            "rate limit",
            "rate_limit",
            "ratelimitexceeded",
            "usage limit",
            "usage_limit_exceeded",
            "too many requests",
            "unauthorized",
            "forbidden",
            "overloaded",
            "bad gateway",
            "service unavailable",
            "internal server error",
            "timed out",
            "request timeout",
            "gateway timeout",
            "read timeout",
            "connect timeout",
            "connection timeout",
            "timeout exceeded",
            "etimedout",
            "unexpected eof",
            "connection closed",
            "connection reset",
            "connection refused",
            "connectionfailed",
            "econnreset",
            "econnrefused",
            "broken pipe",
            "socket hang up",
            "stream disconnected",
            "stream error",
            "proxy_error",
            "network error",
            "network is unreachable",
            "httpconnectionfailed",
            "responsestreamdisconnected",
            "response_stream_disconnected",
            "responsestreamconnectionfailed",
            "response_stream_connection_failed",
        ]
        .iter()
        .any(|m| lower.contains(m))
}

/// 判断远端恢复错误是否明确属于会话/线程缺失或历史损坏（供 Codex 与 ACP 共用单一真源）。
pub(crate) fn is_missing_or_corrupt_session_error(lower: &str, expected_id: Option<&str>) -> bool {
    if is_transient_or_auth_error(lower) {
        return false;
    }
    if [
        "session_not_found",
        "thread_not_found",
        "no conversation found",
        "invalid jsonl",
        "malformed jsonl",
        "corrupt jsonl",
        "corrupted session history",
        "corrupted thread history",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        return true;
    }
    // 只接受错误主体是会话的缺失信息，不把 MCP、配置文件或数据库错误当作历史丢失。
    let words: Vec<_> = lower
        .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_'))
        .filter(|s| !s.is_empty())
        .collect();
    words.iter().enumerate().any(|(i, w)| {
        if !matches!(*w, "session" | "conversation" | "thread") {
            return false;
        }
        let tail = &words[i + 1..];
        let missing = |rest: &[&str]| {
            rest.starts_with(&["not", "found"]) || rest.starts_with(&["does", "not", "exist"])
        };
        missing(tail)
            || tail.starts_with(&["is", "corrupt"])
            || tail.starts_with(&["is", "corrupted"])
            || i > 0 && matches!(words[i - 1], "unknown" | "corrupt" | "corrupted")
            || tail.first().is_some_and(|id| {
                expected_id.is_some_and(|expected| id.eq_ignore_ascii_case(expected))
            }) && missing(&tail[1..])
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn skips_empty_tool_parts_but_preserves_message_whitespace() {
        let items = [
            json!(" A "),
            json!({"text":"  "}),
            json!(null),
            json!({"text":"B"}),
        ];
        assert_eq!(
            join_content_text(items.iter().filter_map(text_part)).as_deref(),
            Some("A\nB")
        );
        assert_eq!(
            join_content_text(["  ", "x "].into_iter()).as_deref(),
            Some("  \nx ")
        );
        assert!(join_content_text([""].into_iter()).is_none());
    }

    #[test]
    fn find_json_object_survives_unclosed_banner_quotes_and_pretty_json() {
        for raw in [
            "Warning: invalid \"config\n{\"status\":\"SUCCESS\",\"v\":1}",
            "Warning: missing \"quote {\"status\":\"SUCCESS\",\"v\":2}",
            "Warning: bad {\"unclosed\n{\"status\":\"SUCCESS\",\"v\":3}",
            "Banner\n{\n  \"status\": \"SUCCESS\",\n  \"v\": 4\n}\n",
        ] {
            let found = find_json_object(raw, |v| str_field(v, "status") == Some("SUCCESS"))
                .expect("应跳过前置噪音并提取有效 JSON 对象");
            assert!(found.get("v").is_some());
        }
        assert!(estimate_json_bytes(&json!({"a": "bc", "n": [1, true, null]})) > 20);
        // 4 MiB 合法数值数组（2M 个 0）不得因数字 8× 高估误撞 32 MiB 入站预算上限。
        let nums = Value::Array(vec![Value::from(0); 2 * 1024 * 1024]);
        let est = estimate_json_bytes(&nums);
        assert!(est <= 5 * 1024 * 1024, "4 MiB 数值数组估算过高: {est}");
        assert_eq!(estimate_number_bytes(&serde_json::Number::from(0)), 1);
        assert_eq!(
            estimate_number_bytes(&serde_json::Number::from(u64::MAX)),
            20
        );
        assert_eq!(
            estimate_number_bytes(&serde_json::Number::from(i64::MIN)),
            20
        );
        assert_eq!(estimate_number_bytes(&serde_json::Number::from(-1)), 2);
        for raw in ["-1.7976931348623157e308", "-2.2250738585072014e-308", "1.5"] {
            let num: serde_json::Number = serde_json::from_str(raw).expect("valid f64 json");
            let est = estimate_number_bytes(&num);
            assert_eq!(est, 24);
            assert!(est >= num.to_string().len(), "浮点估算偏低: {num} -> {est}");
        }
    }

    #[test]
    fn transient_error_classifier_covers_timeouts_overload_and_disconnects() {
        for msg in [
            "http 408 request timeout",
            "http-429",
            "http-429-quota",
            "status_529",
            "status_503_unavailable",
            "status_code=502",
            "http_status: 503",
            "http_status_code=504",
            "api_error_status: 529",
            "error_code: 429",
            "err_code=500",
            "response_code: 502",
            "response_status=503",
            "http/1.1 522",
            "http/2.0 502",
            "http/3.0 503",
            "http/3 429",
            "503 (service unavailable)",
            "bad gateway",
            "service unavailable",
            "internal server error",
            "responsestreamconnectionfailed",
            "response_stream_connection_failed",
            "status 520",
            "error 521",
            "api 523",
            "gateway 524",
            "529 overloaded",
            "usage_limit_exceeded",
            "ratelimitexceeded",
            "etimedout",
            "unexpected eof",
            "connection closed",
            "broken pipe",
            "socket hang up",
            "stream error",
            "proxy_error",
            "network error",
            "httpconnectionfailed",
            "responsestreamdisconnected",
            "response_stream_disconnected",
            "connectionfailed",
            "operation timed out",
            "request timeout",
            "gateway timeout",
            "read timeout",
            "connect timeout",
            "connection timeout",
            "timeout exceeded",
            "connection reset by peer",
            "connection refused",
            "econnreset",
            "econnrefused",
            "stream disconnected before completion",
            "network is unreachable",
        ] {
            assert!(is_transient_or_auth_error(msg), "应识别为瞬态错误: {msg}");
            assert!(!is_missing_or_corrupt_session_error(
                &format!("{msg}: session not found"),
                None
            ));
        }
        // 反向断言：行号/字节号/非 HTTP 标识符以及布尔 timeout 字段/路径名不得误判为瞬态错误。
        assert!(!is_transient_or_auth_error("byte 503"));
        assert!(!is_transient_or_auth_error("error 500 bytes"));
        assert!(!is_transient_or_auth_error("status 503 ms"));
        for not_http in [
            "exit code 500",
            "exit code: 500",
            "return code 401",
            "process exited with code 502",
            "myhttp/2 503",
        ] {
            assert!(
                !is_transient_or_auth_error(not_http),
                "不得误判为 HTTP 状态码: {not_http}"
            );
        }
        for real_missing in [
            "corrupt jsonl at line 500",
            "invalid jsonl at line 429",
            "thr-529-408 session not found",
            r#"{"error":"session not found","timeout":false}"#,
            "session not found in /tmp/timeout-service/s1",
        ] {
            assert!(
                !is_transient_or_auth_error(real_missing),
                "不得误判为瞬态错误: {real_missing}"
            );
            assert!(
                is_missing_or_corrupt_session_error(real_missing, None),
                "应识别为真缺失/损坏: {real_missing}"
            );
        }
    }
}
