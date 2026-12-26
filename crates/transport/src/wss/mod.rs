//! 远程 WSS 盲转中继传输实现（显式 `rustls` TLS + Noise XX 端到端加密）。

mod listener;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderValue};

use crate::shared::{is_valid_relay_id, percent_decode, unmap_ipv4};
use crate::traits::{Channel, TransportError};
use crate::ws::connect_encrypted_ws;

pub use listener::WssListener;

/// 客户端经由远程 WSS 中继建立端到端 Noise XX 加密通道（强制公钥钉扎）。
pub(crate) async fn connect_wss(
    relay_url: &str,
    node_id: &str,
    expected_pub_key: Option<&str>,
    tls_cfg: Option<Arc<rustls::ClientConfig>>,
) -> Result<Box<dyn Channel>, TransportError> {
    validate_node_id(node_id)?;
    let ws_url = build_relay_ws_url(relay_url, "link", "node_id", node_id, false)?;
    let display = sanitize_relay_url_for_pairing(relay_url);
    connect_encrypted_ws(
        &ws_url,
        &display,
        format!("relay:{node_id}"),
        expected_pub_key,
        tls_cfg,
        true,
    )
    .await
}

/// 校验中继节点编号：不能为空、含空白/非 ASCII 可见字符或超过 128 字节。
pub(super) fn validate_node_id(node_id: &str) -> Result<(), TransportError> {
    if !is_valid_relay_id(node_id) {
        return Err(TransportError::Connect(
            "中继节点 ID 非法（须为 1..=128 字节 ASCII 可见字符）".into(),
        ));
    }
    Ok(())
}

/// 校验并规范化中继地址：用标准 `http::Uri` 解析，非本机地址强制要求 `wss://` 且禁止嵌入 `user:pass@`。
pub fn validate_relay_url(raw: &str) -> Result<String, TransportError> {
    let trimmed = raw.trim();
    if trimmed.contains('#') {
        return Err(TransportError::Connect("中继地址不允许包含 # 片段".into()));
    }
    let uri: Uri = trimmed
        .parse()
        .map_err(|err| TransportError::Connect(format!("中继地址格式非法: {err}")))?;
    let scheme = uri.scheme_str().unwrap_or("");
    let is_plain_ws = if scheme.eq_ignore_ascii_case("wss") {
        false
    } else if scheme.eq_ignore_ascii_case("ws") {
        true
    } else {
        return Err(TransportError::Connect(
            "中继地址必须以 wss:// 或 ws:// 开头".into(),
        ));
    };
    let authority = uri
        .authority()
        .ok_or_else(|| TransportError::Connect("中继地址缺少有效主机名".into()))?;
    if authority.as_str().contains('@') {
        return Err(TransportError::Connect(
            "中继地址不允许包含 user:pass@ 凭据，请使用 ?token= 参数".into(),
        ));
    }
    let raw_auth = authority.as_str();
    let raw_host = authority.host();
    let after_host = raw_auth.strip_prefix(raw_host).unwrap_or("");
    let port_valid = after_host.is_empty()
        || after_host.strip_prefix(':').is_some_and(|p| {
            !p.is_empty()
                && p.bytes().all(|b| b.is_ascii_digit())
                && p.parse::<u16>().is_ok_and(|port| port > 0)
        });
    if !port_valid {
        return Err(TransportError::Connect("中继地址主机或端口格式非法".into()));
    }
    let host = if let Some(inner) = raw_host.strip_prefix('[') {
        let Some(v6) = inner.strip_suffix(']') else {
            return Err(TransportError::Connect("IPv6 中继地址缺少右括号".into()));
        };
        if v6.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(TransportError::Connect("IPv6 中继地址非法".into()));
        }
        v6
    } else {
        raw_host
    };
    if host.is_empty() {
        return Err(TransportError::Connect("中继地址缺少有效主机名".into()));
    }
    if is_plain_ws && !is_loopback_host(host) {
        return Err(TransportError::Connect(
            "非本机中继地址必须使用 wss:// 加密传输".into(),
        ));
    }
    if let Some(secret) = extract_relay_token(trimmed) {
        HeaderValue::from_str(&format!("Bearer {secret}"))
            .map_err(|err| TransportError::Connect(format!("中继口令包含非法请求头字符: {err}")))?;
    }
    Ok(format!(
        "{}{}",
        scheme.to_ascii_lowercase(),
        &trimmed[scheme.len()..]
    ))
}

/// 剥离中继地址上的查询参数、片段与用户信息（如 `?token=...`、`user:pass@`），避免泄露到配对码、存储或日志。
pub fn sanitize_relay_url_for_pairing(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = trimmed.split(['?', '#']).next().unwrap_or("");
    let (prefix, rest) = split_leading_scheme(base);
    format!("{prefix}{}", strip_rest_credentials(rest, ""))
        .trim_end_matches('/')
        .to_string()
}

/// 对中继地址做 `Debug` 日志脱敏：复用统一凭据剥离逻辑并显式标注查询串/片段已脱敏。
pub(crate) fn redact_relay_url_for_debug(raw: &str) -> String {
    let trimmed = raw.trim();
    let (before_hash, has_hash) = match trimmed.split_once('#') {
        Some((head, _)) => (head, true),
        None => (trimmed, false),
    };
    let (base, has_query) = match before_hash.split_once('?') {
        Some((head, _)) => (head, true),
        None => (before_hash, false),
    };
    let (prefix, rest) = split_leading_scheme(base);
    let mut out = format!("{prefix}{}", strip_rest_credentials(rest, "[REDACTED]@"));
    if has_query {
        out.push_str("?[REDACTED]");
    }
    if has_hash {
        out.push_str("#[REDACTED]");
    }
    out
}

fn is_plain_host_port(authority: &str) -> bool {
    if authority.is_empty() {
        return false;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((v6, after)) = rest.split_once(']') else {
            return false;
        };
        if v6.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        return after.is_empty()
            || after
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    }
    match authority.split_once(':') {
        None => true,
        Some((host, port)) => {
            !host.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
        }
    }
}

fn split_leading_scheme(s: &str) -> (&str, &str) {
    let bytes = s.as_bytes();
    if let Some(colon) = bytes.iter().position(|&b| b == b':')
        && colon > 0
        && bytes[0].is_ascii_alphabetic()
        && bytes[1..colon]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        && s[colon..].starts_with("://")
    {
        let mut split_at = colon + 3;
        while bytes.get(split_at) == Some(&b'/') {
            split_at += 1;
        }
        return s.split_at(split_at);
    }
    if s.starts_with("//") {
        let mut split_at = 2;
        while bytes.get(split_at) == Some(&b'/') {
            split_at += 1;
        }
        return s.split_at(split_at);
    }
    ("", s)
}

fn find_credential_at(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    for (idx, &b) in bytes.iter().enumerate().rev() {
        if b == b'@' && idx > 0 && bytes[idx - 1] != b'/' {
            return Some(idx);
        }
    }
    None
}

fn strip_path_credentials(path: &str, marker: &str) -> String {
    if !path.contains('@') {
        return path.to_owned();
    }
    if let Some(idx) = path.find("://") {
        let bytes = path.as_bytes();
        let mut extra = idx + 3;
        while bytes.get(extra) == Some(&b'/') {
            extra += 1;
        }
        let (head, nested_rest) = path.split_at(extra);
        return format!("{head}{}", strip_rest_credentials(nested_rest, marker));
    }
    let mut out = String::with_capacity(path.len() + marker.len());
    for (i, seg) in path.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        if let Some((_, tail)) = seg.rsplit_once('@')
            && !seg.starts_with('@')
        {
            out.push_str(marker);
            out.push_str(tail);
        } else {
            out.push_str(seg);
        }
    }
    out
}

fn strip_rest_credentials(rest: &str, marker: &str) -> String {
    let auth_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(auth_end);
    if let Some((_, host_port)) = authority.rsplit_once('@') {
        format!(
            "{marker}{host_port}{}",
            strip_path_credentials(path, marker)
        )
    } else if !path.is_empty() && !is_plain_host_port(authority) {
        if let Some(at_pos) = find_credential_at(rest) {
            let after_at = &rest[at_pos + 1..];
            format!("{marker}{}", strip_path_credentials(after_at, marker))
        } else {
            format!("{authority}{}", strip_path_credentials(path, marker))
        }
    } else {
        format!("{authority}{}", strip_path_credentials(path, marker))
    }
}

pub(super) fn build_relay_ws_url(
    relay_url: &str,
    route: &str,
    param_key: &str,
    param_val: &str,
    include_query: bool,
) -> Result<String, TransportError> {
    let normalized = validate_relay_url(relay_url)?;
    Ok(build_relay_ws_url_normalized(
        &normalized,
        route,
        param_key,
        param_val,
        include_query,
    ))
}

fn build_relay_ws_url_normalized(
    normalized: &str,
    route: &str,
    param_key: &str,
    param_val: &str,
    include_query: bool,
) -> String {
    let query = normalized
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(""));
    let base = sanitize_relay_url_for_pairing(normalized);
    let encoded_val = percent_encode_param(param_val);
    let mut out = format!("{base}/{route}?{param_key}={encoded_val}");
    if include_query
        && let Some(q) = query
        && !q.is_empty()
    {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let raw_key = pair.split_once('=').map_or(pair, |(k, _)| k);
            let decoded_key = percent_decode(raw_key);
            // 解码后再比对，防止 %74oken 或 %6eode_id 绕过剥离与防覆盖过滤。
            if decoded_key == "token" || decoded_key == param_key {
                continue;
            }
            out.push('&');
            out.push_str(pair);
        }
    }
    out
}

/// 构造 Hub 侧连接中继的 HTTP 升级请求：将 `token` 从 URL 迁入 `Authorization: Bearer` 头，避免进入代理/反代访问日志。
pub(super) fn build_relay_request(
    relay_url: &str,
    route: &str,
    param_key: &str,
    param_val: &str,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, TransportError> {
    let normalized = validate_relay_url(relay_url)?;
    let token = extract_relay_token(&normalized);
    let ws_url = build_relay_ws_url_normalized(&normalized, route, param_key, param_val, true);
    let mut req = ws_url
        .into_client_request()
        .map_err(|err| TransportError::Connect(format!("构造中继请求失败: {err}")))?;
    if let Some(secret) = token {
        let val = HeaderValue::from_str(&format!("Bearer {secret}"))
            .map_err(|err| TransportError::Connect(format!("中继口令包含非法请求头字符: {err}")))?;
        req.headers_mut().insert(AUTHORIZATION, val);
    }
    Ok(req)
}

fn extract_relay_token(raw: &str) -> Option<String> {
    let query = raw.split_once('?')?.1.split('#').next().unwrap_or("");
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && percent_decode(k) == "token"
            && !v.is_empty()
        {
            return Some(percent_decode(v));
        }
    }
    None
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| unmap_ipv4(ip).is_loopback())
}

fn percent_encode_param(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
