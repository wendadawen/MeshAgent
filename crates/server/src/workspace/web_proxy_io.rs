//! `web_proxy` 底层 HTTP/WebSocket 传输辅助：预读头回放流、升级判定、路径切分与 JSON 响应写出。

use std::collections::HashSet;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use crate::workspace::loopback_mcp::TokenBook;

use futures_util::{Sink, SinkExt};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Message, handshake::server::ErrorResponse, http::StatusCode};

use super::{ProxyInner, WRITE_TIMEOUT};

/// 令牌簿、已吊销会话集与启用开关共用同一把锁，彻底消除归档吊销或禁用开关时的 TOCTOU 重签窗口。
pub(super) struct ProxyTokens {
    pub(super) enabled: bool,
    revoked_owners: HashSet<String>,
    pub(super) book: TokenBook<watch::Sender<bool>>,
}

impl ProxyTokens {
    pub(super) fn new() -> Self {
        Self {
            enabled: true,
            revoked_owners: HashSet::new(),
            book: TokenBook::default(),
        }
    }

    pub(super) fn is_owner_allowed(&self, owner_id: &str) -> bool {
        self.enabled && !self.revoked_owners.contains(owner_id)
    }

    pub(super) fn resolve(&self, token: &str) -> Option<(String, watch::Receiver<bool>)> {
        if !self.enabled {
            return None;
        }
        let (owner, tx) = self.book.resolve(token)?;
        if self.revoked_owners.contains(owner) {
            return None;
        }
        Some((owner.to_owned(), tx.subscribe()))
    }

    pub(super) fn revoke_owner(&mut self, owner_id: &str) -> Option<watch::Sender<bool>> {
        self.revoked_owners.insert(owner_id.to_owned());
        self.book.revoke_returning_meta(owner_id)
    }

    pub(super) fn reopen_owner(&mut self, owner_id: &str) {
        self.revoked_owners.remove(owner_id);
    }
}

const WS_SEND_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) async fn send_ws_timed(sink: &mut (impl Sink<Message> + Unpin), msg: Message) -> bool {
    matches!(
        tokio::time::timeout(WS_SEND_TIMEOUT, sink.send(msg)).await,
        Ok(Ok(()))
    )
}

/// 构造标准 CDP `-32000` JSON-RPC 错误帧（供 CDP 代理统一复用）。
pub(super) fn cdp_error_response(
    id: Option<&Value>,
    session_id: Option<&Value>,
    message: &str,
    reason: &str,
) -> Value {
    let mut err = json!({
        "id": id.cloned().unwrap_or(Value::Null),
        "error": {
            "code": -32000,
            "message": message,
            "data": { "reason": reason }
        }
    });
    if let Some(sid) = session_id {
        err["sessionId"] = sid.clone();
    }
    err
}

pub(super) fn is_upgrade(head: &str) -> bool {
    head.lines().skip(1).any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("upgrade")
                && value
                    .split(',')
                    .any(|v| v.trim().eq_ignore_ascii_case("websocket"))
        })
    })
}

pub(super) struct PrefixedStream {
    prefix: io::Cursor<Vec<u8>>,
    stream: TcpStream,
}

impl PrefixedStream {
    pub(super) fn new(raw: Vec<u8>, stream: TcpStream) -> Self {
        Self {
            prefix: io::Cursor::new(raw),
            stream,
        }
    }
}

impl AsyncRead for PrefixedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.prefix.position() < self.prefix.get_ref().len() as u64 {
            Pin::new(&mut self.prefix).poll_read(cx, buf)
        } else {
            Pin::new(&mut self.stream).poll_read(cx, buf)
        }
    }
}

impl AsyncWrite for PrefixedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

pub(super) async fn send_all_json(
    sink: &mut (impl Sink<Message> + Unpin),
    frames: Vec<Value>,
) -> bool {
    for frame in frames {
        if !send_ws_timed(sink, Message::Text(frame.to_string().into())).await {
            return false;
        }
    }
    true
}

pub(super) async fn wait_revoked(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&revoked| revoked).await;
}

pub(super) fn ws_err(status: StatusCode, msg: &str) -> ErrorResponse {
    let mut resp = ErrorResponse::new(Some(msg.to_owned()));
    *resp.status_mut() = status;
    resp
}

pub(super) fn split_token_path(path: &str) -> Option<(&str, &str)> {
    let trimmed = path.split('?').next()?.trim_start_matches('/');
    let (token, rest) = trimmed.split_once('/')?;
    (!token.is_empty() && !rest.is_empty()).then_some((token, rest))
}

pub(super) fn extract_ws_path(ws_url: &str) -> Option<&str> {
    let idx = ws_url.find("/devtools/")?;
    Some(&ws_url[idx..])
}

pub(super) async fn write_http_json(
    stream: &mut TcpStream,
    status: u16,
    body: &Value,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Bad Gateway",
    };
    let json = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        json.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&json).await?;
    stream.shutdown().await
}

/// `WebCdpProxy` HTTP 端点路由（`/json/version`、`/json/list`、`/json`）与单会话目标隔离过滤。
pub(super) async fn handle_http(proxy: Arc<ProxyInner>, mut stream: TcpStream, req: &str) {
    let mut parts = req.lines().next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    if !matches!(method, "GET" | "HEAD") {
        let _ = timeout(
            WRITE_TIMEOUT,
            write_http_json(&mut stream, 405, &json!({"error": "method not allowed"})),
        )
        .await;
        return;
    }
    let (code, payload) = match split_token_path(path).filter(|(_, r)| {
        matches!(
            r.trim_end_matches('/'),
            "json/version" | "json/list" | "json"
        )
    }) {
        None => (404, json!({"error": "not found"})),
        Some((token, rest)) => match proxy.resolve_token(token) {
            None => (403, json!({"error": "forbidden"})),
            Some((owner_id, _)) => {
                if rest.trim_end_matches('/') == "json/version" {
                    match proxy.web.fetch_cdp_version().await {
                        Err(e) => (502, json!({"error": e.to_string()})),
                        Ok((_, mut ver)) => {
                            if let Some(p) = ver
                                .get("webSocketDebuggerUrl")
                                .and_then(Value::as_str)
                                .and_then(extract_ws_path)
                            {
                                ver["webSocketDebuggerUrl"] = Value::String(format!(
                                    "ws://127.0.0.1:{}/{token}{p}",
                                    proxy.addr.port()
                                ));
                            }
                            (200, ver)
                        }
                    }
                } else {
                    match proxy.web.fetch_cdp_targets().await {
                        Err(e) => (502, json!({"error": e.to_string()})),
                        Ok((_, targets)) => (
                            200,
                            Value::Array(
                                targets
                                    .into_iter()
                                    .filter(|t| proxy.web.is_target_owned(&t.id, &owner_id))
                                    .map(|t| {
                                        let ws_url = extract_ws_path(&t.ws_url)
                                            .map(|p| {
                                                format!(
                                                    "ws://127.0.0.1:{}/{token}{p}",
                                                    proxy.addr.port()
                                                )
                                            })
                                            .unwrap_or_default();
                                        json!({
                                            "id": t.id,
                                            "type": "page",
                                            "title": t.title,
                                            "url": t.url,
                                            "webSocketDebuggerUrl": ws_url
                                        })
                                    })
                                    .collect(),
                            ),
                        ),
                    }
                }
            }
        },
    };
    let _ = timeout(WRITE_TIMEOUT, write_http_json(&mut stream, code, &payload)).await;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpStream;

    use super::super::{HTTP_READ_TIMEOUT, MAX_HTTP_REQ_BYTES, WebCdpProxy};
    use super::is_upgrade;
    use crate::workspace::web::WebPreviewManager;
    use crate::workspace::web_http::read_http_head;

    #[tokio::test]
    async fn fragmented_long_upgrade_and_header_limit() {
        let (mut r, mut w) = tokio::io::duplex(37);
        let req = format!(
            "GET /token/ HTTP/1.1\r\nX-Long: {}\r\nuPgRaDe:\t WeBsOcKeT\r\n\r\n",
            "a".repeat(3000)
        );
        let (read, write) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                read_http_head(&mut r, MAX_HTTP_REQ_BYTES, HTTP_READ_TIMEOUT),
                w.write_all(req.as_bytes())
            )
        })
        .await
        .unwrap();
        write.unwrap();
        let (raw, end) = read.unwrap();
        assert_eq!(&raw[..end], req.as_bytes());
        assert!(is_upgrade(&req));
        assert!(!is_upgrade(
            "GET / HTTP/1.1\r\nX-Upgrade: websocket\r\n\r\n"
        ));
        assert!(
            read_http_head(
                &mut vec![b'x'; MAX_HTTP_REQ_BYTES + 1].as_slice(),
                MAX_HTTP_REQ_BYTES,
                HTTP_READ_TIMEOUT,
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn prefixed_stream_replays_long_request_to_websocket_handshake() {
        let web = WebPreviewManager::new(std::env::temp_dir());
        let proxy = WebCdpProxy::start(web).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut client = TcpStream::connect(proxy.addr).await.unwrap();
            let req = format!(
                "GET /invalid/devtools/browser/x HTTP/1.1\r\nHost: localhost\r\nX-Pad: {}\r\nUpgrade:\twebsocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
                "x".repeat(3000)
            );
            client.write_all(req.as_bytes()).await.unwrap();
            let (raw, _) = read_http_head(&mut client, MAX_HTTP_REQ_BYTES, HTTP_READ_TIMEOUT)
                .await
                .unwrap();
            assert!(raw.starts_with(b"HTTP/1.1 403"));
        })
        .await
        .unwrap();
        proxy.shutdown_handle().notify_waiters();
    }
}
