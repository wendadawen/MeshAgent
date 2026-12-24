//! 宿主机隔离浏览器 CDP 回环 HTTP/WS 极简安全传输工具（防 SSRF、防 CRLF 走私、兼容 IPv6 `[::1]`）。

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
    let (connect_host, port) = parse_loopback_authority(authority)?;
    let host_part = if connect_host.contains(':') {
        format!("[{connect_host}]")
    } else {
        connect_host
    };
    Ok(format!("ws://{host_part}:{port}{path}"))
}

/// 校验并规范化浏览器导航网址（放行 `http://`、`https://`、`file://`、`about:blank`、本机绝对路径与裸域名自动补全）。
pub(super) fn validate_cdp_navigate_url(raw: &str) -> Result<String, WorkspaceError> {
    use tokio_tungstenite::tungstenite::http::Uri;

    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(WorkspaceError::InvalidPath("导航地址无效".into()));
    }
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return Ok("about:blank".to_owned());
    }
    if trimmed.starts_with('/') {
        return Ok(format!("file://{}", trimmed.replace(' ', "%20")));
    }
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("file://") {
        let rest = &trimmed[7..];
        if rest.is_empty() {
            return Err(WorkspaceError::InvalidPath("本地文件地址缺少路径".into()));
        }
        return Ok(format!("file://{}", rest.replace(' ', "%20")));
    }
    if has_forbidden_ctrl_or_ws(trimmed) {
        return Err(WorkspaceError::InvalidPath("导航地址无效".into()));
    }
    let before_delim = trimmed.split(['/', '?', '#']).next().unwrap_or("");
    let has_explicit_scheme = if let Some((scheme, rest)) = before_delim.split_once(':') {
        let valid_scheme = !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        let is_port = !rest.is_empty()
            && rest.parse::<u16>().is_ok()
            && !matches!(
                scheme.to_ascii_lowercase().as_str(),
                "javascript" | "data" | "file" | "chrome" | "about" | "blob" | "vbscript"
            );
        valid_scheme && !is_port
    } else {
        false
    };
    if has_explicit_scheme {
        let uri = trimmed
            .parse::<Uri>()
            .map_err(|_| WorkspaceError::InvalidPath("导航地址格式无效".into()))?;
        let scheme = uri.scheme_str().unwrap_or("");
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return Err(WorkspaceError::InvalidPath(
                "仅支持访问 http://、https://、file:// 或 about:blank 网址".into(),
            ));
        }
        if uri.host().is_none_or(str::is_empty) {
            return Err(WorkspaceError::InvalidPath("导航地址缺少有效主机名".into()));
        }
        return Ok(trimmed.to_owned());
    }
    let probe = format!("https://{trimmed}");
    let uri = probe
        .parse::<Uri>()
        .map_err(|_| WorkspaceError::InvalidPath("导航地址格式无效".into()))?;
    let host = uri
        .host()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| WorkspaceError::InvalidPath("导航地址缺少有效主机名".into()))?;
    let is_loopback = host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || host == "[::1]"
        || host == "::1";
    if is_loopback {
        Ok(format!("http://{trimmed}"))
    } else {
        Ok(probe)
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

pub(super) fn parse_loopback_authority(authority: &str) -> Result<(String, u16), WorkspaceError> {
    if authority.is_empty() || authority.contains('@') || has_forbidden_ctrl_or_ws(authority) {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：不允许包含凭据或非法主机格式".into(),
        ));
    }
    let (host, port_str) = if let Some(rest) = authority.strip_prefix("[::1]") {
        match rest.strip_prefix(':') {
            Some(p) => ("[::1]", p),
            None => return Err(WorkspaceError::InvalidPath("无效 IPv6 回环地址".into())),
        }
    } else if let Some((h, p)) = authority.split_once(':') {
        (h, p)
    } else {
        return Err(WorkspaceError::InvalidPath("缺少有效端口号".into()));
    };

    let connect_host = match host {
        "127.0.0.1" | "localhost" => "127.0.0.1".to_owned(),
        "[::1]" => "::1".to_owned(),
        _ => {
            return Err(WorkspaceError::InvalidPath(
                "安全限制：仅允许连接 Hub 本机回环调试端口".into(),
            ));
        }
    };
    let port = port_str
        .parse::<u16>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| WorkspaceError::InvalidPath(format!("无效端口号: {port_str}")))?;
    Ok((connect_host, port))
}

/// 向本机 `127.0.0.1:<port>` 的 Chrome CDP HTTP 接口发起 GET 请求。
pub(super) async fn cdp_http_get(port: u16, path: &str) -> Result<(u16, Vec<u8>), WorkspaceError> {
    cdp_http_request("GET", port, path, HTTP_TIMEOUT).await
}

/// 有界限时读取 HTTP 头直到 `\r\n\r\n`，返回 `(已读原始字节, 头部含分隔符结束偏移)`。
pub(super) async fn read_http_head<R: tokio::io::AsyncRead + Unpin>(
    stream: &mut R,
    max_bytes: usize,
    timeout: Duration,
) -> std::io::Result<(Vec<u8>, usize)> {
    let mut raw = Vec::with_capacity(1024);
    let mut chunk = vec![0u8; 4096];
    let deadline = tokio::time::Instant::now() + timeout;
    while raw.len() < max_bytes {
        let start = raw.len().saturating_sub(3);
        let limit = chunk.len().min(max_bytes - raw.len());
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "读取本机 HTTP 头超时",
            ));
        }
        let n = tokio::time::timeout(remain, stream.read(&mut chunk[..limit]))
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "读取本机 HTTP 头超时")
            })??;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(offset) = raw[start..].windows(4).position(|s| s == b"\r\n\r\n") {
            return Ok((raw, start + offset + 4));
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "HTTP 头超出体积上限",
    ))
}

/// 向本机 `127.0.0.1:<port>` 的 Chrome CDP HTTP 接口发起极简请求（仅支持 `Content-Length` 与 EOF 终止）。
pub(super) async fn cdp_http_request(
    method: &str,
    port: u16,
    path: &str,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), WorkspaceError> {
    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(("127.0.0.1", port)))
        .await
        .map_err(|_| WorkspaceError::Io(format!("连接本机 CDP 端口 127.0.0.1:{port} 超时")))?
        .map_err(|err| {
            WorkspaceError::Io(format!("无法连接本机 CDP 端口 127.0.0.1:{port}: {err}"))
        })?;

    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: MeshAgent-Browser/1.0\r\nAccept: */*\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    tokio::time::timeout(timeout, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| WorkspaceError::Io("发送本机 CDP 请求超时".into()))?
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;

    let deadline = tokio::time::Instant::now() + timeout;
    let (mut raw, head_end_incl) = read_http_head(&mut stream, 64 * 1024, timeout)
        .await
        .map_err(|err| WorkspaceError::Io(format!("读取本机 CDP 响应头失败: {err}")))?;
    let header_end = head_end_incl - 4;

    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = header_text.lines();
    let status = lines
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(502);
    let mut content_length = None;
    for (key, value) in lines.filter_map(|line| line.split_once(':')) {
        if key.trim().eq_ignore_ascii_case("content-length") {
            let size = value
                .trim()
                .parse::<usize>()
                .map_err(|_| WorkspaceError::Io("无效的 CDP 响应长度".into()))?;
            if size > MAX_HTTP_BODY_BYTES || content_length.replace(size).is_some() {
                return Err(WorkspaceError::Io("CDP 响应长度超限或重复".into()));
            }
        }
    }

    let mut body = raw.split_off(header_end + 4);
    tokio::time::timeout_at(deadline, async {
        if let Some(expected) = content_length {
            let start = body.len().min(expected);
            body.resize(expected, 0);
            stream.read_exact(&mut body[start..]).await?;
        } else {
            let remaining = MAX_HTTP_BODY_BYTES + 1 - body.len();
            stream.take(remaining as u64).read_to_end(&mut body).await?;
        }
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(|_| WorkspaceError::Io("读取本机 CDP 响应超时".into()))?
    .map_err(|err| WorkspaceError::Io(format!("读取本机 CDP 响应失败: {err}")))?;
    if body.len() > MAX_HTTP_BODY_BYTES {
        return Err(WorkspaceError::Io("CDP 响应体超限".into()));
    }
    Ok((status, body))
}

/// 统一百分比编码：保留 RFC 3986 非保留字符及调用方指定的额外安全字节（如路径 `/`、` :`）。
pub(super) fn percent_encode(raw: &str, extra_safe: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~')
            || extra_safe.contains(&b)
        {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub(super) fn percent_encode_query(raw: &str) -> String {
    percent_encode(raw, &[])
}

/// 查询指定回环 CDP 端口的 `/json/version` 元数据。
pub(super) async fn cdp_version_json(port: u16) -> Result<serde_json::Value, WorkspaceError> {
    let (status, bytes) = cdp_http_get(port, "/json/version").await?;
    if status >= 400 {
        return Err(WorkspaceError::Io(format!(
            "CDP /json/version 返回状态码 {status}"
        )));
    }
    serde_json::from_slice(&bytes)
        .map_err(|err| WorkspaceError::Io(format!("解析 CDP 版本信息失败: {err}")))
}

/// 校验并提取指定回环 CDP 端口的浏览器级调试 WebSocket 地址。
pub(super) async fn cdp_browser_endpoint(port: u16) -> Result<String, WorkspaceError> {
    let version = cdp_version_json(port).await?;
    let raw = version
        .get("webSocketDebuggerUrl")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| WorkspaceError::BrowserConnection("浏览器未返回调试实例地址".into()))?;
    let endpoint = normalize_loopback_ws_url(raw)?;
    if endpoint
        .parse::<tokio_tungstenite::tungstenite::http::Uri>()
        .is_ok_and(|uri| {
            uri.port_u16() == Some(port) && uri.path().starts_with("/devtools/browser/")
        })
    {
        return Ok(endpoint);
    }
    Err(WorkspaceError::BrowserConnection(
        "浏览器调试实例地址无效".into(),
    ))
}

/// 查询指定回环 CDP 端口上当前全部存活的页面目标清单。
pub(super) async fn cdp_list_targets(
    port: u16,
) -> Result<Vec<mesh_protocol::CdpTargetInfo>, WorkspaceError> {
    if port == 0 {
        return Err(WorkspaceError::InvalidPath("CDP 端口必须大于 0".into()));
    }
    let (status, bytes) = cdp_http_get(port, "/json/list").await?;
    if status >= 400 {
        return Err(WorkspaceError::Io(format!(
            "CDP 端口 {port} 返回状态码 {status}"
        )));
    }
    let list: Vec<serde_json::Value> = serde_json::from_slice(&bytes)
        .map_err(|err| WorkspaceError::Io(format!("解析 CDP 页面列表失败: {err}")))?;
    Ok(list
        .iter()
        .filter_map(crate::workspace::web_cdp::parse_cdp_target)
        .collect())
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
            validate_cdp_navigate_url("github.com/example").ok(),
            Some("https://github.com/example".to_owned())
        );
        assert_eq!(
            validate_cdp_navigate_url("localhost:5173").ok(),
            Some("http://localhost:5173".to_owned())
        );
        assert_eq!(
            validate_cdp_navigate_url("localhost.attacker.com/login").ok(),
            Some("https://localhost.attacker.com/login".to_owned())
        );
        assert_eq!(
            validate_cdp_navigate_url("example.com/?next=https://foo.test").ok(),
            Some("https://example.com/?next=https://foo.test".to_owned())
        );
        assert_eq!(
            validate_cdp_navigate_url("file:///Users/alice/my doc/index.html#sec").ok(),
            Some("file:///Users/alice/my%20doc/index.html#sec".to_owned())
        );
        assert_eq!(
            validate_cdp_navigate_url("/Users/alice/demo.html").ok(),
            Some("file:///Users/alice/demo.html".to_owned())
        );
        assert_eq!(
            validate_cdp_navigate_url("about:blank").ok(),
            Some("about:blank".to_owned())
        );
        assert!(validate_cdp_navigate_url("file://").is_err());
        assert!(validate_cdp_navigate_url("javascript:alert(1)").is_err());
        assert!(validate_cdp_navigate_url("javascript:123").is_err());
        assert!(validate_cdp_navigate_url("chrome://settings").is_err());
        assert!(validate_target_id("ABC-123_def").is_ok());
        assert!(validate_target_id("../bad").is_err());
    }

    #[tokio::test]
    async fn cdp_http_returns_immediately_on_keepalive_content_length() {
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
            let _ = sock.read_u8().await;
        });

        let (status, bytes) =
            cdp_http_request("GET", port, "/json/version", Duration::from_millis(500))
                .await
                .expect("must not wait for EOF");
        assert_eq!(status, 200);
        assert_eq!(bytes, br#"{"Browser":"Chrome/158.0"}"#);
        server.abort();
    }

    #[tokio::test]
    async fn rejects_oversized_and_truncated_responses() {
        for (header, size) in [
            (
                format!("Content-Length: {}\r\n", MAX_HTTP_BODY_BYTES + 1),
                0,
            ),
            ("Content-Length: 2\r\n".into(), 1),
            (String::new(), MAX_HTTP_BODY_BYTES + 1),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let serve = async {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = sock.read(&mut [0u8; 512]).await.unwrap();
                sock.write_all(format!("HTTP/1.1 200 OK\r\n{header}\r\n").as_bytes())
                    .await
                    .unwrap();
                let _ = sock.write_all(&vec![b'x'; size]).await;
            };
            let (result, ()) = tokio::join!(cdp_http_get(port, "/"), serve);
            assert!(result.is_err());
        }
    }
}
