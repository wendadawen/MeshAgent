//! 远程 WSS 盲转中继传输实现（显式 `rustls` TLS + Noise XX 端到端加密）。

mod listener;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderValue};

use crate::shared::{is_valid_relay_id, percent_decode, percent_decode_strict, unmap_ipv4};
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

/// 校验并按 `http::Uri` 严格拆解中继地址（`check_query` 为真时同步校验查询串）：
/// 返回 `(小写协议, authority, path, optional_query)`。
fn parse_relay_uri(
    raw: &str,
    check_query: bool,
) -> Result<(String, String, String, Option<String>), TransportError> {
    if raw.is_empty() || raw.bytes().any(|b| b.is_ascii_control()) || raw.trim() != raw {
        return Err(TransportError::Connect(
            "中继地址不允许包含首尾空白或控制字符".into(),
        ));
    }
    if raw.contains('#') {
        return Err(TransportError::Connect("中继地址不允许包含 # 片段".into()));
    }
    let uri: Uri = raw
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
    if check_query {
        validate_relay_query(raw)?;
    }
    Ok((
        scheme.to_ascii_lowercase(),
        raw_auth.to_owned(),
        uri.path().to_owned(),
        uri.query().map(str::to_owned),
    ))
}

/// 校验并规范化中继地址：用标准 `http::Uri` 解析，非本机地址强制要求 `wss://` 且禁止嵌入 `user:pass@`。
/// 拒绝首尾空白/控制字符、非法 UTF-8 百分比编码及任何重复 `token` 参数中的 CRLF。
pub fn validate_relay_url(raw: &str) -> Result<String, TransportError> {
    let (scheme, _, _, _) = parse_relay_uri(raw, true)?;
    Ok(format!("{scheme}{}", &raw[scheme.len()..]))
}

const MAX_PERCENT_DECODE_PASSES: usize = 8;

/// 严格多轮百分比解码（封顶 8 轮），拒绝非法 UTF-8（如 `%FF%FE`）与恶意嵌套编码。
fn percent_decode_iter_strict(raw: &str) -> Result<String, TransportError> {
    let mut cur = raw.to_owned();
    for _ in 0..MAX_PERCENT_DECODE_PASSES {
        let next = percent_decode_strict(&cur)
            .map_err(|_| TransportError::Connect("中继地址查询参数包含非法 UTF-8".into()))?;
        if next == cur {
            return Ok(cur);
        }
        cur = next;
    }
    Err(TransportError::Connect(
        "中继地址查询参数编码嵌套过深".into(),
    ))
}

fn has_control_after_iter_decode(raw: &str) -> bool {
    let mut cur = raw.to_owned();
    for _ in 0..MAX_PERCENT_DECODE_PASSES {
        if cur.bytes().any(|b| b.is_ascii_control()) {
            return true;
        }
        let next = percent_decode(&cur);
        if next == cur {
            return false;
        }
        cur = next;
    }
    true
}

fn validate_relay_query(raw: &str) -> Result<(), TransportError> {
    let Some((_, query)) = raw.split_once('?') else {
        return Ok(());
    };
    let mut seen_token = false;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_val) = pair.split_once('=').unwrap_or((pair, ""));
        let key_canon = percent_decode_iter_strict(raw_key)?;
        let val_once = percent_decode_strict(raw_val)
            .map_err(|_| TransportError::Connect("中继地址查询参数包含非法 UTF-8".into()))?;
        if key_canon.bytes().any(|b| b.is_ascii_control())
            || val_once.bytes().any(|b| b.is_ascii_control())
            || has_control_after_iter_decode(raw_val)
        {
            return Err(TransportError::Connect(
                "中继地址查询参数不允许包含控制字符或 CRLF".into(),
            ));
        }
        if key_canon.eq_ignore_ascii_case("token") {
            if seen_token {
                return Err(TransportError::Connect(
                    "中继地址不允许重复携带多个 token 参数".into(),
                ));
            }
            seen_token = true;
            if !val_once.is_empty() {
                HeaderValue::from_str(&format!("Bearer {val_once}")).map_err(|err| {
                    TransportError::Connect(format!("中继口令包含非法请求头字符: {err}"))
                })?;
            }
        }
    }
    Ok(())
}

/// 剥离中继地址上的查询参数、片段与用户信息（如 `?token=...`、`user:pass@`），避免泄露到配对码、存储或日志。
/// 对已合法且 `authority` 不含 `@` 的 `ws://` / `wss://` URL 严格保留原 `scheme://authority`，绝不对合法 `host:port`
/// 触发启发式 `strip_rest_credentials`，杜绝路径含 `@` 引发主机劫持与口令外泄。
pub fn sanitize_relay_url_for_pairing(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = trimmed.split(['?', '#']).next().unwrap_or("");
    if let Ok((scheme, authority, path, _)) = parse_relay_uri(base, false) {
        let clean_path = strip_path_credentials(&path, "", false);
        return format!("{scheme}://{authority}{clean_path}")
            .trim_end_matches('/')
            .to_string();
    }
    let (prefix, rest) = split_leading_scheme(base);
    format!("{prefix}{}", strip_rest_credentials(rest, "", false))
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
    let mut out = format!(
        "{prefix}{}",
        strip_rest_credentials(rest, "[REDACTED]@", true)
    );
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
            || after.strip_prefix(':').is_some_and(|p| {
                !p.is_empty()
                    && p.bytes().all(|b| b.is_ascii_digit())
                    && p.parse::<u16>().is_ok_and(|port| port > 0)
            });
    }
    match authority.split_once(':') {
        None => true,
        Some((host, port)) => {
            !host.is_empty()
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && port.parse::<u16>().is_ok_and(|p| p > 0)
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

fn strip_path_segments(path: &str, marker: &str) -> String {
    let mut out = String::with_capacity(path.len() + marker.len());
    for (i, seg) in path.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        // 仅保留 lone 前导 @handle（如 /@alice），剥离 user:pass@host 与 @secret@host。
        if let Some((before, tail)) = seg.rsplit_once('@')
            && !before.is_empty()
        {
            out.push_str(marker);
            out.push_str(tail);
        } else {
            out.push_str(seg);
        }
    }
    out
}

fn strip_path_credentials(path: &str, marker: &str, redact_colon_host_port: bool) -> String {
    if !path.contains('@') {
        return path.to_owned();
    }
    if let Some(idx) = path.find("://") {
        let bytes = path.as_bytes();
        let mut extra = idx + 3;
        while bytes.get(extra) == Some(&b'/') {
            extra += 1;
        }
        let (before_scheme, nested_rest) = path.split_at(extra);
        // 嵌套 `://` 前的路径段同样可能携带 `user:pass@`，不得早退原样放行。
        return format!(
            "{}{}",
            strip_path_segments(before_scheme, marker),
            strip_rest_credentials(nested_rest, marker, redact_colon_host_port)
        );
    }
    strip_path_segments(path, marker)
}

fn strip_rest_credentials(rest: &str, marker: &str, redact_colon_host_port: bool) -> String {
    let auth_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(auth_end);
    if let Some((_, host_port)) = authority.rsplit_once('@') {
        return format!(
            "{marker}{host_port}{}",
            strip_path_credentials(path, marker, redact_colon_host_port)
        );
    }
    if !path.is_empty() {
        let plain = is_plain_host_port(authority);
        // 回退净化路径严禁把合法 `host:port`（含 `[::1]:443`）当凭据剥离；仅日志脱敏对非方括号 `host:port` 保守遮罩，
        // 进入本分支时只可能为非法 authority 或日志脱敏模式，统一在完整 `rest` 上查找凭据 `@` 即可。
        let suspect_user_pass = !plain
            || (redact_colon_host_port && !authority.starts_with('[') && authority.contains(':'));
        if suspect_user_pass && let Some(at_pos) = find_credential_at(rest) {
            let after_at = &rest[at_pos + 1..];
            return format!(
                "{marker}{}",
                strip_path_credentials(after_at, marker, redact_colon_host_port)
            );
        }
    }
    format!(
        "{authority}{}",
        strip_path_credentials(path, marker, redact_colon_host_port)
    )
}

pub(super) fn build_relay_ws_url(
    relay_url: &str,
    route: &str,
    param_key: &str,
    param_val: &str,
    include_query: bool,
) -> Result<String, TransportError> {
    let normalized = validate_relay_url(relay_url)?;
    build_relay_ws_url_normalized(&normalized, route, param_key, param_val, include_query)
}

fn is_reserved_query_key(raw_key: &str, param_key: &str) -> bool {
    // 多轮严格解码并忽略大小写，拦截 TOKEN、%74oken、%2574oken 及非法编码绕过（失败闭锁）。
    let Ok(decoded) = percent_decode_iter_strict(raw_key) else {
        return true;
    };
    decoded.eq_ignore_ascii_case("token") || decoded.eq_ignore_ascii_case(param_key)
}

/// 严格按 `http::Uri` 分离 `scheme`/`authority`/`path`/`query` 拼装请求地址，
/// 绝不调用启发式 `strip_rest_credentials`，并在返回前复验 `scheme` 与 `authority` 未被改写。
fn build_relay_ws_url_normalized(
    normalized: &str,
    route: &str,
    param_key: &str,
    param_val: &str,
    include_query: bool,
) -> Result<String, TransportError> {
    let (scheme, authority, raw_path, query) = parse_relay_uri(normalized, false)?;
    let path = raw_path.trim_end_matches('/');
    let encoded_val = percent_encode_param(param_val);
    let mut out = format!("{scheme}://{authority}{path}/{route}?{param_key}={encoded_val}");
    if include_query
        && let Some(q) = query
        && !q.is_empty()
    {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let raw_key = pair.split_once('=').map_or(pair, |(k, _)| k);
            if is_reserved_query_key(raw_key, param_key) {
                continue;
            }
            out.push('&');
            out.push_str(pair);
        }
    }
    let checked: Uri = out
        .parse()
        .map_err(|err| TransportError::Connect(format!("构造中继地址非法: {err}")))?;
    if checked.scheme_str() != Some(scheme.as_str())
        || checked.authority().map(|a| a.as_str()) != Some(authority.as_str())
    {
        return Err(TransportError::Connect(
            "中继地址拼装异常：协议或主机端口发生偏移".into(),
        ));
    }
    Ok(out)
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
    let ws_url = build_relay_ws_url_normalized(&normalized, route, param_key, param_val, true)?;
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
            && let Ok(key) = percent_decode_iter_strict(k)
            && key.eq_ignore_ascii_case("token")
            && !v.is_empty()
        {
            return percent_decode_strict(v).ok();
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
