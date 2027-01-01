//! 宿主机隔离浏览器 CDP 回环 HTTP/WS 极简安全传输工具（防 SSRF、防 CRLF 走私、兼容 IPv6 `[::1]`）。

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::workspace::traits::WorkspaceError;

#[path = "web_http_url.rs"]
mod url_guard;
pub(super) use url_guard::{collect_blocked_ports, parse_cdp_navigate_url};

pub(super) const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;

/// 桌面端内置浏览器 CDP `/json/list` 解析出的页面目标元数据（仅服务端内部使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::workspace) struct CdpTargetInfo {
    pub id: String,
    pub title: String,
    pub url: String,
    pub ws_url: String,
    pub owner: Option<String>,
    pub reclaimable: bool,
    pub last_used: u64,
}

fn parse_cdp_target(item: &serde_json::Value) -> Option<CdpTargetInfo> {
    if item
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        != "page"
    {
        return None;
    }
    let id = item.get("id").and_then(serde_json::Value::as_str)?;
    let raw_ws = item
        .get("webSocketDebuggerUrl")
        .and_then(serde_json::Value::as_str)?;
    let ws_url = normalize_loopback_ws_url(raw_ws).ok()?;
    Some(CdpTargetInfo {
        id: id.to_owned(),
        owner: item["meshOwner"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        reclaimable: item["meshReclaimable"] == true,
        last_used: item["meshLastUsed"].as_u64().unwrap_or_default(),
        title: item
            .get("title")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("新标签页")
            .to_owned(),
        url: item
            .get("url")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("about:blank")
            .to_owned(),
        ws_url,
    })
}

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

/// 向本机 `127.0.0.1:<port>` 的桌面端内置 Chromium CDP HTTP 接口发起 GET 请求。
pub(super) async fn cdp_http_get(
    port: u16,
    token: Option<&str>,
    path: &str,
) -> Result<(u16, Vec<u8>), WorkspaceError> {
    cdp_http_request("GET", port, token, path, HTTP_TIMEOUT).await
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

/// 向本机 `127.0.0.1:<port>` 的桌面端内置 Chromium CDP HTTP 接口发起极简请求（支持可选 Bearer 令牌）。
pub(super) async fn cdp_http_request(
    method: &str,
    port: u16,
    token: Option<&str>,
    path: &str,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), WorkspaceError> {
    let auth_header = match token {
        Some(t) if !t.is_empty() && !has_forbidden_ctrl_or_ws(t) => {
            format!("Authorization: Bearer {t}\r\n")
        }
        Some(_) => {
            return Err(WorkspaceError::InvalidPath(
                "桌面端浏览器令牌包含非法字符".into(),
            ));
        }
        None => String::new(),
    };
    let deadline = tokio::time::Instant::now() + timeout;
    let mut stream = tokio::time::timeout_at(deadline, TcpStream::connect(("127.0.0.1", port)))
        .await
        .map_err(|_| WorkspaceError::Io(format!("连接本机 CDP 端口 127.0.0.1:{port} 超时")))?
        .map_err(|err| {
            WorkspaceError::Io(format!("无法连接本机 CDP 端口 127.0.0.1:{port}: {err}"))
        })?;

    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth_header}User-Agent: MeshAgent-Browser/1.0\r\nAccept: */*\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    tokio::time::timeout_at(deadline, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| WorkspaceError::Io("发送本机 CDP 请求超时".into()))?
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;

    let head_remain = deadline.saturating_duration_since(tokio::time::Instant::now());
    let (mut raw, head_end_incl) = read_http_head(&mut stream, 64 * 1024, head_remain)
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
    let mut is_chunked = false;
    for (key, value) in lines.filter_map(|line| line.split_once(':')) {
        let name = key.trim();
        if name.eq_ignore_ascii_case("content-length") {
            let size = value
                .trim()
                .parse::<usize>()
                .map_err(|_| WorkspaceError::Io("无效的 CDP 响应长度".into()))?;
            if size > MAX_HTTP_BODY_BYTES || content_length.replace(size).is_some() {
                return Err(WorkspaceError::Io("CDP 响应长度超限或重复".into()));
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && value
                .split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
        {
            is_chunked = true;
        }
    }
    if is_chunked && content_length.is_some() {
        return Err(WorkspaceError::Io(
            "CDP 响应同时包含 Transfer-Encoding 与 Content-Length".into(),
        ));
    }

    let mut body = raw.split_off(header_end + 4);
    if is_chunked {
        let decoded = read_chunked_body_until(&mut stream, body, deadline).await?;
        return Ok((status, decoded));
    }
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

async fn read_more_chunked(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    tmp: &mut [u8; 4096],
    deadline: tokio::time::Instant,
) -> Result<(), WorkspaceError> {
    let n = tokio::time::timeout_at(deadline, stream.read(tmp))
        .await
        .map_err(|_| WorkspaceError::Io("读取本机 CDP chunked 响应超时".into()))?
        .map_err(|err| WorkspaceError::Io(format!("读取本机 CDP chunked 响应失败: {err}")))?;
    if n == 0 {
        return Err(WorkspaceError::Io("CDP chunked 响应体不完整".into()));
    }
    buf.extend_from_slice(&tmp[..n]);
    Ok(())
}

/// 流式解码 `Transfer-Encoding: chunked`，识别 `0\r\n...\r\n` 终结分块后立即返回，避免 HTTP/1.1 Keep-Alive 卡死。
async fn read_chunked_body_until(
    stream: &mut TcpStream,
    mut buf: Vec<u8>,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, WorkspaceError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut tmp = [0u8; 4096];
    loop {
        let rel_end = loop {
            if let Some(idx) = buf[pos..].windows(2).position(|w| w == b"\r\n") {
                break idx;
            }
            if buf.len().saturating_sub(pos) > 8192 {
                return Err(WorkspaceError::Io("CDP chunked 长度行超限".into()));
            }
            read_more_chunked(stream, &mut buf, &mut tmp, deadline).await?;
        };
        let size_line = std::str::from_utf8(&buf[pos..pos + rel_end])
            .map_err(|_| WorkspaceError::Io("CDP chunked 长度行无效".into()))?;
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex, 16)
            .map_err(|_| WorkspaceError::Io("CDP chunked 长度解析失败".into()))?;
        pos += rel_end + 2;
        if chunk_len == 0 {
            // 读取可选 trailer 直到空行 `\r\n`（当无 trailer 时即紧接的 `\r\n`）。
            loop {
                if buf.get(pos..pos + 2) == Some(b"\r\n") {
                    return Ok(out);
                }
                if let Some(end) = buf[pos..].windows(4).position(|w| w == b"\r\n\r\n") {
                    let _ = end;
                    return Ok(out);
                }
                if buf.len().saturating_sub(pos) > 16 * 1024 {
                    return Err(WorkspaceError::Io("CDP chunked trailer 超限".into()));
                }
                read_more_chunked(stream, &mut buf, &mut tmp, deadline).await?;
            }
        }
        if out.len().saturating_add(chunk_len) > MAX_HTTP_BODY_BYTES {
            return Err(WorkspaceError::Io("CDP chunked 响应体超限".into()));
        }
        let need_end = pos
            .checked_add(chunk_len)
            .and_then(|e| e.checked_add(2))
            .ok_or_else(|| WorkspaceError::Io("CDP chunked 长度溢出".into()))?;
        while buf.len() < need_end {
            read_more_chunked(stream, &mut buf, &mut tmp, deadline).await?;
        }
        if &buf[pos + chunk_len..need_end] != b"\r\n" {
            return Err(WorkspaceError::Io("CDP chunked 分块尾界无效".into()));
        }
        out.extend_from_slice(&buf[pos..pos + chunk_len]);
        pos = need_end;
        if pos > 8192 {
            buf.drain(..pos);
            pos = 0;
        }
    }
}

#[cfg(test)]
fn decode_chunked_body(raw: &[u8]) -> Result<Vec<u8>, WorkspaceError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let Some(rel_end) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Err(WorkspaceError::Io("CDP chunked 响应体不完整".into()));
        };
        let size_line = std::str::from_utf8(&raw[pos..pos + rel_end])
            .map_err(|_| WorkspaceError::Io("CDP chunked 长度行无效".into()))?;
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex, 16)
            .map_err(|_| WorkspaceError::Io("CDP chunked 长度解析失败".into()))?;
        pos += rel_end + 2;
        if chunk_len == 0 {
            return Ok(out);
        }
        if out.len().saturating_add(chunk_len) > MAX_HTTP_BODY_BYTES {
            return Err(WorkspaceError::Io("CDP chunked 响应体超限".into()));
        }
        let end = pos
            .checked_add(chunk_len)
            .filter(|&e| e + 2 <= raw.len())
            .ok_or_else(|| WorkspaceError::Io("CDP chunked 数据截断".into()))?;
        if &raw[end..end + 2] != b"\r\n" {
            return Err(WorkspaceError::Io("CDP chunked 分块尾界无效".into()));
        }
        out.extend_from_slice(&raw[pos..end]);
        pos = end + 2;
    }
}

/// 查询指定回环 CDP 端口的 `/json/version` 元数据。
pub(super) async fn cdp_version_json(
    port: u16,
    token: Option<&str>,
) -> Result<serde_json::Value, WorkspaceError> {
    let (status, bytes) = cdp_http_get(port, token, "/json/version").await?;
    if status >= 400 {
        return Err(WorkspaceError::Io(format!(
            "CDP /json/version 返回状态码 {status}"
        )));
    }
    serde_json::from_slice(&bytes)
        .map_err(|err| WorkspaceError::Io(format!("解析 CDP 版本信息失败: {err}")))
}

/// 校验并提取指定回环 CDP 端口的浏览器级调试 WebSocket 地址。
pub(super) async fn cdp_browser_endpoint(
    port: u16,
    token: Option<&str>,
) -> Result<String, WorkspaceError> {
    let version = cdp_version_json(port, token).await?;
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
    token: Option<&str>,
) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
    if port == 0 {
        return Err(WorkspaceError::InvalidPath("CDP 端口必须大于 0".into()));
    }
    let (status, bytes) = cdp_http_get(port, token, "/json/list").await?;
    if status >= 400 {
        return Err(WorkspaceError::Io(format!(
            "CDP 端口 {port} 返回状态码 {status}"
        )));
    }
    let list: Vec<serde_json::Value> = serde_json::from_slice(&bytes)
        .map_err(|err| WorkspaceError::Io(format!("解析 CDP 页面列表失败: {err}")))?;
    Ok(list.iter().filter_map(parse_cdp_target).collect())
}

/// 关闭指定回环 CDP 端口上的单个页面目标（经 `GET /json/close/{id}` 并携带可选 Bearer 令牌）。
pub(super) async fn cdp_close_target(
    port: u16,
    token: Option<&str>,
    target_id: &str,
    evict: bool,
) -> Result<(), WorkspaceError> {
    let tid = validate_target_id(target_id)?;
    let query = if evict { "?evict" } else { "" };
    let (status, _) = cdp_http_get(port, token, &format!("/json/close/{tid}{query}")).await?;
    if status >= 400 {
        return Err(WorkspaceError::Io(format!(
            "CDP 关闭标签 {tid} 返回状态码 {status}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_loopback_ws_and_target_ids() {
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
            parse_cdp_navigate_url("localhost:5173", &[9222]).ok(),
            Some("http://localhost:5173".to_owned())
        );
        assert!(parse_cdp_navigate_url("file:///Users/alice/demo.html", &[]).is_err());
        assert!(parse_cdp_navigate_url("http://127.0.0.1:9222/json/list", &[9222]).is_err());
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

        let (status, bytes) = cdp_http_request(
            "GET",
            port,
            None,
            "/json/version",
            Duration::from_millis(500),
        )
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
            let (result, ()) = tokio::join!(cdp_http_get(port, None, "/"), serve);
            assert!(result.is_err());
        }
    }

    #[tokio::test]
    async fn decodes_chunked_transfer_encoding_and_rejects_smuggling_headers() {
        let body = b"{\"ok\":true}";
        let chunked = format!("{:x}\r\n{}\r\n0\r\n\r\n", body.len(), "{\"ok\":true}");
        let raw_resp = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{chunked}"
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let serve = async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock.read(&mut [0u8; 512]).await.unwrap();
            sock.write_all(raw_resp.as_bytes()).await.unwrap();
        };
        let (res, ()) = tokio::join!(cdp_http_get(port, None, "/json/list"), serve);
        let (status, decoded) = res.expect("chunked 应成功解码");
        assert_eq!(status, 200);
        assert_eq!(decoded, body);
        assert!(decode_chunked_body(b"5\r\nhel").is_err());

        // Keep-Alive 连接上收到 chunked 终结块 `0\r\n\r\n` 必须立即返回，不得阻塞至超时。
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        let server2 = tokio::spawn(async move {
            let (mut sock, _) = listener2.accept().await.unwrap();
            let _ = sock.read(&mut [0u8; 512]).await.unwrap();
            let resp =
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.read_u8().await;
        });
        let (st2, b2) = cdp_http_request("GET", port2, None, "/", Duration::from_millis(500))
            .await
            .expect("chunked keep-alive 应立即返回");
        assert_eq!(st2, 200);
        assert_eq!(b2, b"hello");
        server2.abort();
    }
}
