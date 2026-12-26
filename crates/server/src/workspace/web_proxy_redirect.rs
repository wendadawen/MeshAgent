//! CDP `Fetch.fulfillRequest` / `Fetch.continueResponse` 重定向响应头校验（`Location` / `Refresh`）。

use std::borrow::Cow;

use serde_json::Value;

use crate::workspace::web_http::parse_cdp_navigate_url;

/// 校验 `Fetch.fulfillRequest` / `Fetch.continueResponse` 响应头中的 `Location` / `Refresh` 重定向目标，阻断 SSRF 与 CRLF 走私。
pub(super) fn validate_fetch_response_headers(
    val: &Value,
    blocked_ports: &[u16],
) -> Result<(), &'static str> {
    let Some(raw) = val
        .pointer("/params/responseHeaders")
        .filter(|v| !v.is_null())
    else {
        return Ok(());
    };
    let headers = raw.as_array().ok_or("安全限制：responseHeaders 格式无效")?;
    for item in headers {
        let (Some(name), Some(value)) = (
            item.get("name").and_then(Value::as_str),
            item.get("value").and_then(Value::as_str),
        ) else {
            return Err("安全限制：responseHeaders 缺少合法 name/value");
        };
        if [name, value]
            .iter()
            .any(|s| s.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)))
        {
            return Err("安全限制：响应头禁止包含换行或空字符");
        }
        let hdr = name.trim();
        if hdr.eq_ignore_ascii_case("location") {
            validate_redirect_url(value, blocked_ports)?;
        } else if hdr.eq_ignore_ascii_case("refresh")
            && let Some(target) = extract_refresh_url(value)
        {
            validate_redirect_url(target, blocked_ports)?;
        }
    }
    Ok(())
}

fn validate_redirect_url(raw: &str, blocked_ports: &[u16]) -> Result<(), &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("重定向目标地址包含非法空白或控制字符");
    }
    let b = trimmed.as_bytes();
    let candidate =
        if b[0] == b'\\' || (b[0] == b'/' && b.get(1).is_some_and(|&c| c == b'/' || c == b'\\')) {
            Cow::Owned(format!(
                "http://{}",
                trimmed.trim_start_matches(['/', '\\'])
            ))
        } else if matches!(b[0], b'/' | b'?' | b'#')
            || trimmed.starts_with("./")
            || trimmed.starts_with("../")
        {
            return Ok(());
        } else {
            Cow::Borrowed(trimmed)
        };
    parse_cdp_navigate_url(&candidate, blocked_ports)
        .map(|_| ())
        .map_err(|_| "重定向目标地址无效或命中协议/SSRF 安全限制")
}

/// 字节安全解析 HTTP `Refresh` 头中的跳转 URL：
/// - 绝不对任意 UTF-8 文本做裸字节切片（防止 `0;a中` 触发 panic）；
/// - 兼容前导 `+`/`-`、连续分隔符 `;`/`,` 与前置参数（如 `+0;url=...`、`0; ;url=...`、`0;foo=1;url=...`）。
pub(super) fn extract_refresh_url(raw: &str) -> Option<&str> {
    let mut s = raw.trim_ascii_start();
    if let Some(after_sign) = s.strip_prefix(['+', '-']) {
        s = after_sign;
    }
    if s.as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_digit() || *b == b'.')
    {
        let end = s
            .find(|c: char| c == ';' || c == ',' || c.is_ascii_whitespace())
            .unwrap_or(s.len());
        s = &s[end..];
    }
    s = s.trim_ascii_start();
    let mut first_param: Option<&str> = None;
    for raw_part in s.split([';', ',']) {
        let part = raw_part.trim_ascii_start();
        if part.is_empty() {
            continue;
        }
        if part
            .as_bytes()
            .get(..3)
            .is_some_and(|head| head.eq_ignore_ascii_case(b"url"))
            && let Some(rest) = part[3..].trim_ascii_start().strip_prefix('=')
        {
            let target = strip_optional_quotes(rest.trim_ascii_start());
            return (!target.is_empty()).then_some(target);
        }
        if first_param.is_none() {
            first_param = Some(part);
        }
    }
    let target = strip_optional_quotes(first_param?);
    (!target.is_empty()).then_some(target)
}

fn strip_optional_quotes(raw: &str) -> &str {
    let s = if let Some(rest) = raw.strip_prefix('\'') {
        rest.split('\'').next().unwrap_or(rest)
    } else if let Some(rest) = raw.strip_prefix('"') {
        rest.split('"').next().unwrap_or(rest)
    } else {
        raw
    };
    s.trim()
}

/// 以 `(sessionId, id)` 复合键索引请求响应（仅规范化 IEEE-754 精确整数范围 `[-2^53, 2^53]` 内的等值浮点），
/// 防止 `i64::MAX as f64` 向上舍入到 `2^63` 后饱和转换产生 ID 碰撞。
pub(super) fn cdp_id_key(val: &Value) -> Option<(String, String)> {
    const MAX_EXACT_F64_INT: f64 = 9_007_199_254_740_992.0; // 2^53
    let id = val.get("id").filter(|v| !v.is_null())?;
    let sid = val.get("sessionId").and_then(Value::as_str).unwrap_or("");
    let norm = if let Some(n) = id.as_i64() {
        n.to_string()
    } else if let Some(n) = id.as_u64() {
        n.to_string()
    } else if let Some(f) = id.as_f64()
        && f.is_finite()
        && f.fract() == 0.0
        && (-MAX_EXACT_F64_INT..=MAX_EXACT_F64_INT).contains(&f)
    {
        (f as i64).to_string()
    } else {
        serde_json::to_string(id).ok()?
    };
    Some((sid.to_owned(), norm))
}

pub(super) fn json_str<'a>(val: &'a Value, ptr: &str) -> Option<&'a str> {
    val.pointer(ptr)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

pub(super) fn has_top_level_session_id(val: &Value) -> bool {
    val.get("sessionId").is_some_and(|v| !v.is_null())
}

pub(super) fn is_reserved_client_id(val: &Value) -> bool {
    val.get("id").is_some_and(|id| {
        id.as_i64().is_some_and(|n| n < 0) || id.as_f64().is_some_and(|n| n < 0.0)
    })
}
