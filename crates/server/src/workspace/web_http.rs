//! 宿主机真实浏览器 CDP 回环 HTTP/WS 安全解析与传输工具（防 SSRF、防 CRLF 走私、兼容 IPv6 `[::1]`）。

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::workspace::traits::WorkspaceError;

pub(super) const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const PROBE_TIMEOUT: Duration = Duration::from_millis(250);
pub(super) const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;

fn has_forbidden_ctrl_or_ws(s: &str) -> bool {
    s.bytes().any(|b| b <= 0x20 || b == 0x7f)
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

/// 校验并规范化浏览器导航网址（支持任意 `http://` / `https://` 与裸域名自动补全，严禁 `file://` / `javascript:` / `chrome://`）。
pub(super) fn validate_cdp_navigate_url(raw: &str) -> Result<String, WorkspaceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || has_forbidden_ctrl_or_ws(trimmed) {
        return Err(WorkspaceError::InvalidPath("导航地址无效".into()));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Ok(trimmed.to_owned());
    }
    if lower.contains("://")
        || lower.starts_with("javascript:")
        || lower.starts_with("data:")
        || lower.starts_with("file:")
        || lower.starts_with("chrome:")
        || lower.starts_with("about:")
    {
        return Err(WorkspaceError::InvalidPath(
            "仅允许访问 http:// 或 https:// 网址".into(),
        ));
    }
    if lower.starts_with("localhost")
        || lower.starts_with("127.0.0.1")
        || lower.starts_with("[::1]")
    {
        Ok(format!("http://{trimmed}"))
    } else {
        Ok(format!("https://{trimmed}"))
    }
}

/// 校验 CDP 标签页 target_id（仅允许 ASCII 字母、数字、`-`、`_`，防路径穿越与 CRLF）。
pub(super) fn validate_target_id(id: &str) -> Result<&str, WorkspaceError> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(WorkspaceError::InvalidPath("无效的浏览器标签页 ID".into()));
    }
    Ok(trimmed)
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
                "安全限制：仅允许连接 Hub 本机回环调试端口".into(),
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
    loopback_http_request(
        "GET",
        connect_host,
        display_host,
        port,
        path_and_query,
        HTTP_TIMEOUT,
    )
    .await
}

pub(super) async fn loopback_http_request(
    method: &str,
    connect_host: &str,
    display_host: &str,
    port: u16,
    path_and_query: &str,
    timeout: Duration,
) -> Result<(u16, String, Vec<u8>), WorkspaceError> {
    let addr = if connect_host.contains(':') {
        format!("[{connect_host}]:{port}")
    } else {
        format!("{connect_host}:{port}")
    };
    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(&addr))
        .await
        .map_err(|_| WorkspaceError::Io(format!("连接本机端口 {addr} 超时")))?
        .map_err(|err| WorkspaceError::Io(format!("无法连接本机服务 {addr}: {err}")))?;

    let req = format!(
        "{method} {path_and_query} HTTP/1.1\r\nHost: {display_host}:{port}\r\nUser-Agent: MeshAgent-Browser/1.0\r\nAccept: */*\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    tokio::time::timeout(timeout, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| WorkspaceError::Io("发送本机 HTTP 请求超时".into()))?
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;

    let mut raw = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    let header_end = loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if raw.len() >= 64 * 1024 {
            return Err(WorkspaceError::Io("本机 HTTP 响应头过大".into()));
        }
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return Err(WorkspaceError::Io("读取本机 HTTP 响应头超时".into()));
        }
        let mut buf = [0u8; 4096];
        let n = tokio::time::timeout(remain, stream.read(&mut buf))
            .await
            .map_err(|_| WorkspaceError::Io("读取本机 HTTP 响应头超时".into()))?
            .map_err(|err| WorkspaceError::Io(err.to_string()))?;
        if n == 0 {
            return Err(WorkspaceError::Io("无效的 HTTP 响应头".into()));
        }
        raw.extend_from_slice(&buf[..n]);
    };

    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = header_text.lines();
    let status = lines
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(502);
    let mut content_type = "text/plain; charset=utf-8".to_owned();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for (k, v) in lines.filter_map(|line| line.split_once(':')) {
        let key = k.trim();
        let val = v.trim();
        if key.eq_ignore_ascii_case("content-type") {
            content_type = val.to_owned();
        } else if key.eq_ignore_ascii_case("content-length") {
            if let Ok(n) = val.parse::<usize>() {
                content_length = Some(n.min(MAX_HTTP_BODY_BYTES));
            }
        } else if key.eq_ignore_ascii_case("transfer-encoding")
            && val.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }

    let body_start = header_end + 4;
    let mut body = raw[body_start..].to_vec();
    let no_body = status == 204 || status == 304 || method.eq_ignore_ascii_case("HEAD");

    if !no_body {
        if let Some(expected) = content_length {
            while body.len() < expected {
                let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remain.is_zero() {
                    return Err(WorkspaceError::Io("读取本机 HTTP 响应超时".into()));
                }
                let mut buf = [0u8; 8192];
                let n = tokio::time::timeout(remain, stream.read(&mut buf))
                    .await
                    .map_err(|_| WorkspaceError::Io("读取本机 HTTP 响应超时".into()))?
                    .map_err(|err| WorkspaceError::Io(err.to_string()))?;
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&buf[..n]);
            }
            body.truncate(expected);
        } else if chunked {
            while !is_chunked_complete(&body) && body.len() < MAX_HTTP_BODY_BYTES {
                let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remain.is_zero() {
                    return Err(WorkspaceError::Io("读取本机 HTTP 分块响应超时".into()));
                }
                let mut buf = [0u8; 8192];
                let n = tokio::time::timeout(remain, stream.read(&mut buf))
                    .await
                    .map_err(|_| WorkspaceError::Io("读取本机 HTTP 分块响应超时".into()))?
                    .map_err(|err| WorkspaceError::Io(err.to_string()))?;
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&buf[..n]);
            }
            body = decode_chunked(&body);
        } else {
            let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
            let mut rest = Vec::new();
            let _ = tokio::time::timeout(
                remain,
                (&mut stream)
                    .take(MAX_HTTP_BODY_BYTES.saturating_sub(body.len()) as u64)
                    .read_to_end(&mut rest),
            )
            .await;
            body.extend_from_slice(&rest);
        }
    }
    body.truncate(MAX_HTTP_BODY_BYTES);
    Ok((status, content_type, body))
}

fn is_chunked_complete(mut data: &[u8]) -> bool {
    while let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
        let size_line = String::from_utf8_lossy(&data[..pos]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_hex, 16) else {
            return false;
        };
        data = &data[pos + 2..];
        if size == 0 {
            return data.len() >= 2;
        }
        if data.len() < size + 2 {
            return false;
        }
        data = &data[size + 2..];
    }
    false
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

pub(super) fn percent_encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_loopback_ws_and_browser_urls() {
        assert!(normalize_loopback_ws_url("ws://127.0.0.1:80@169.254.169.254/devtools").is_err());
        assert!(normalize_loopback_ws_url("ws://127.0.0.1:9222/a\r\nX: 1").is_err());
        assert_eq!(
            normalize_loopback_ws_url("ws://localhost:9222/devtools/page/1").ok(),
            Some("ws://127.0.0.1:9222/devtools/page/1".to_owned())
        );
        assert_eq!(
            normalize_loopback_ws_url("ws://[::1]:9222/devtools/page/1").ok(),
            Some("ws://[::1]:9222/devtools/page/1".to_owned())
        );
        assert_eq!(
            validate_cdp_navigate_url("github.com/wendadawen").ok(),
            Some("https://github.com/wendadawen".to_owned())
        );
        assert_eq!(
            validate_cdp_navigate_url("localhost:5173").ok(),
            Some("http://localhost:5173".to_owned())
        );
        assert!(validate_cdp_navigate_url("file:///etc/passwd").is_err());
        assert!(validate_cdp_navigate_url("javascript:alert(1)").is_err());
        assert!(validate_cdp_navigate_url("chrome://settings").is_err());
        assert!(validate_target_id("ABC-123_def").is_ok());
        assert!(validate_target_id("../bad").is_err());
    }

    #[tokio::test]
    async fn loopback_http_returns_immediately_on_keepalive_content_length() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 512];
            let _ = sock.read(&mut req_buf).await;
            let body = br#"{"Browser":"Chrome/158.0"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.expect("write head");
            sock.write_all(body).await.expect("write body");
            // 模拟 Chrome CDP HTTP/1.1 keep-alive：发完响应体后保持 TCP 连接不主动关闭。
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let (status, ct, bytes) = loopback_http_request(
            "GET",
            "127.0.0.1",
            "127.0.0.1",
            port,
            "/json/version",
            Duration::from_millis(500),
        )
        .await
        .expect("must not wait for EOF");
        assert_eq!(status, 200);
        assert!(ct.contains("application/json"));
        assert_eq!(bytes, br#"{"Browser":"Chrome/158.0"}"#);
        server.abort();
    }
}
