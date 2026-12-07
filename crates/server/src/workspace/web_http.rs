//! 第 5 期网页标签的本机回环 HTTP/WS 安全解析与抓取工具（防 SSRF、防 CRLF 走私、兼容 IPv6 `[::1]`）。

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::workspace::traits::WorkspaceError;

pub(super) const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;

pub(super) struct ParsedLoopback {
    /// 用于 TCP 连接的目标地址（`127.0.0.1` 或 `::1`，规避 DNS Rebinding）。
    pub(super) connect_host: String,
    /// 用于展示和 HTTP Host 头的合法主机名（IPv6 保留方括号 `[::1]`）。
    pub(super) display_host: String,
    pub(super) port: u16,
    pub(super) path_and_query: String,
}

fn has_forbidden_ctrl_or_ws(s: &str) -> bool {
    s.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

/// 解析本机回环 HTTP URL；严格拒绝 userinfo (`@`)、CRLF/空白注入与非回环主机。
pub(super) fn parse_loopback_http_url(raw: &str) -> Result<ParsedLoopback, WorkspaceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || has_forbidden_ctrl_or_ws(trimmed) {
        return Err(WorkspaceError::InvalidPath(
            "URL 包含非法空白或控制字符".into(),
        ));
    }
    let normalized = if let Some(rest) = trimmed.strip_prefix("http://") {
        rest
    } else if trimmed.starts_with("localhost")
        || trimmed.starts_with("127.0.0.1")
        || trimmed.starts_with("[::1]")
    {
        trimmed
    } else {
        return Err(WorkspaceError::InvalidPath(
            "网页预览仅支持 Hub 本机 http://localhost:<端口> 或 http://127.0.0.1:<端口>".into(),
        ));
    };

    let (authority, raw_path) = match normalized.find(['/', '?']) {
        Some(idx) => {
            let suffix = &normalized[idx..];
            let p = if suffix.starts_with('?') {
                format!("/{suffix}")
            } else {
                suffix.to_owned()
            };
            (&normalized[..idx], p)
        }
        None => (normalized, "/".to_owned()),
    };
    let path_and_query = raw_path
        .split_once('#')
        .map_or(raw_path.clone(), |(before, _)| before.to_owned());

    let (connect_host, display_host, port) = parse_loopback_authority(authority, Some(80))?;
    Ok(ParsedLoopback {
        connect_host,
        display_host,
        port,
        path_and_query,
    })
}

/// 校验并规范化本机回环 CDP WebSocket URL（将 `localhost` 改写为 `127.0.0.1` 防止 DNS Rebinding）。
pub(super) fn normalize_loopback_ws_url(raw: &str) -> Result<String, WorkspaceError> {
    let trimmed = raw.trim();
    if has_forbidden_ctrl_or_ws(trimmed) {
        return Err(WorkspaceError::InvalidPath(
            "CDP WebSocket 地址包含非法字符".into(),
        ));
    }
    let rest = trimmed
        .strip_prefix("ws://")
        .ok_or_else(|| WorkspaceError::InvalidPath("仅允许附着本机 ws:// 回环 CDP 地址".into()))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (connect_host, _, port) = parse_loopback_authority(authority, None)?;
    let host_part = if connect_host.contains(':') {
        format!("[{connect_host}]")
    } else {
        connect_host
    };
    Ok(format!("ws://{host_part}:{port}{path}"))
}

/// 校验 CDP 导航地址，禁止 `file://` / `javascript:` / `chrome://` 等敏感协议。
pub(super) fn validate_cdp_navigate_url(raw: &str) -> Result<String, WorkspaceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || has_forbidden_ctrl_or_ws(trimmed) {
        return Err(WorkspaceError::InvalidPath("导航地址无效".into()));
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err(WorkspaceError::InvalidPath(
            "CDP 导航仅允许 http:// 或 https:// 地址".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn parse_loopback_authority(
    authority: &str,
    default_port: Option<u16>,
) -> Result<(String, String, u16), WorkspaceError> {
    if authority.is_empty() || authority.contains('@') || has_forbidden_ctrl_or_ws(authority) {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：不允许包含凭据或非法主机格式".into(),
        ));
    }
    let (host, port_str) = if let Some(rest) = authority.strip_prefix("[::1]") {
        if rest.is_empty() {
            ("[::1]", None)
        } else if let Some(p) = rest.strip_prefix(':') {
            ("[::1]", Some(p))
        } else {
            return Err(WorkspaceError::InvalidPath("无效 IPv6 回环地址".into()));
        }
    } else if let Some((h, p)) = authority.split_once(':') {
        (h, Some(p))
    } else {
        (authority, None)
    };

    let (connect_host, display_host) = match host {
        "127.0.0.1" => ("127.0.0.1".to_owned(), "127.0.0.1".to_owned()),
        "localhost" => ("127.0.0.1".to_owned(), "localhost".to_owned()),
        "[::1]" => ("::1".to_owned(), "[::1]".to_owned()),
        _ => {
            return Err(WorkspaceError::InvalidPath(
                "安全限制：仅允许访问 Hub 本机回环地址（localhost / 127.0.0.1 / [::1]）".into(),
            ));
        }
    };
    let port = match (port_str, default_port) {
        (Some(p), _) => p
            .parse::<u16>()
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| WorkspaceError::InvalidPath(format!("无效端口号: {p}")))?,
        (None, Some(def)) => def,
        (None, None) => return Err(WorkspaceError::InvalidPath("缺少有效端口号".into())),
    };
    Ok((connect_host, display_host, port))
}

pub(super) async fn loopback_http_get(
    connect_host: &str,
    display_host: &str,
    port: u16,
    path_and_query: &str,
) -> Result<(u16, String, Vec<u8>), WorkspaceError> {
    let addr = if connect_host.contains(':') {
        format!("[{connect_host}]:{port}")
    } else {
        format!("{connect_host}:{port}")
    };
    let mut stream = tokio::time::timeout(HTTP_TIMEOUT, TcpStream::connect(&addr))
        .await
        .map_err(|_| WorkspaceError::Io(format!("连接本机端口 {addr} 超时")))?
        .map_err(|err| WorkspaceError::Io(format!("无法连接本机服务 {addr}: {err}")))?;

    let req = format!(
        "GET {path_and_query} HTTP/1.1\r\nHost: {display_host}:{port}\r\nUser-Agent: MeshAgent-Preview/1.0\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    tokio::time::timeout(HTTP_TIMEOUT, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| WorkspaceError::Io("发送本机 HTTP 请求超时".into()))?
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;

    let mut raw = Vec::new();
    tokio::time::timeout(
        HTTP_TIMEOUT,
        (&mut stream)
            .take((MAX_HTTP_BODY_BYTES + 64 * 1024) as u64)
            .read_to_end(&mut raw),
    )
    .await
    .map_err(|_| WorkspaceError::Io("读取本机 HTTP 响应超时".into()))?
    .map_err(|err| WorkspaceError::Io(err.to_string()))?;

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| WorkspaceError::Io("无效的 HTTP 响应头".into()))?;
    let header_text = String::from_utf8_lossy(&raw[..split]);
    let mut lines = header_text.lines();
    let status = lines
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(502);
    let mut content_type = "text/plain; charset=utf-8".to_owned();
    let mut chunked = false;
    for (k, v) in lines.filter_map(|line| line.split_once(':')) {
        let val = v.trim();
        if k.trim().eq_ignore_ascii_case("content-type") {
            content_type = val.to_owned();
        } else if k.trim().eq_ignore_ascii_case("transfer-encoding")
            && val.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }
    let mut body = if chunked {
        decode_chunked(&raw[split + 4..])
    } else {
        raw[split + 4..].to_vec()
    };
    body.truncate(MAX_HTTP_BODY_BYTES);
    Ok((status, content_type, body))
}

fn decode_chunked(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
        let size_line = String::from_utf8_lossy(&data[..pos]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        data = &data[pos + 2..];
        if size == 0 || data.len() < size {
            break;
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
        if out.len() >= MAX_HTTP_BODY_BYTES {
            break;
        }
    }
    out
}

pub(super) fn inject_base_tag(html: &str, base_href: &str) -> String {
    if html.to_ascii_lowercase().contains("<base ") {
        return html.to_owned();
    }
    let tag = format!("<base href=\"{base_href}\">");
    if let Some(pos) = html.to_ascii_lowercase().find("<head>") {
        let idx = pos + 6;
        return format!("{}{}{}", &html[..idx], tag, &html[idx..]);
    }
    format!("{tag}{html}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_validator_blocks_ssrf_userinfo_crlf_and_handles_ipv6() {
        assert!(parse_loopback_http_url("http://127.0.0.1:3000/app").is_ok());
        assert!(parse_loopback_http_url("localhost:5173").is_ok());
        let ipv6 = parse_loopback_http_url("http://[::1]:8080/ok");
        assert!(ipv6.is_ok());
        if let Ok(p) = ipv6 {
            assert_eq!(p.connect_host, "::1");
            assert_eq!(p.display_host, "[::1]");
            assert_eq!(p.port, 8080);
        }
        assert!(parse_loopback_http_url("http://169.254.169.254/latest").is_err());
        assert!(parse_loopback_http_url("http://example.com").is_err());
        assert!(parse_loopback_http_url("http://127.0.0.1:80/a\r\nHost: evil").is_err());
        assert!(parse_loopback_http_url("http://127.0.0.1:80@169.254.169.254/").is_err());

        assert_eq!(
            normalize_loopback_ws_url("ws://localhost:9222/devtools/page/1").ok(),
            Some("ws://127.0.0.1:9222/devtools/page/1".to_owned())
        );
        assert!(normalize_loopback_ws_url("ws://127.0.0.1:80@169.254.169.254/ws").is_err());
        assert!(normalize_loopback_ws_url("ws://192.168.1.5:9222/devtools/page/1").is_err());
        assert!(validate_cdp_navigate_url("https://example.com").is_ok());
        assert!(validate_cdp_navigate_url("file:///etc/passwd").is_err());
        assert!(validate_cdp_navigate_url("javascript:alert(1)").is_err());
    }
}
