//! 在有界、限时读取完整请求头之后分流，握手必须收到原始字节（含预读的后续数据）。
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::timeout;

use super::{HTTP_READ_TIMEOUT, MAX_HTTP_REQ_BYTES, WebCdpProxy, handle_http, handle_ws};

pub(super) async fn accept_loop<S, T, F, A>(shutdown: S, mut accept: A, on_accept: impl Fn(T))
where
    S: Future<Output = ()>,
    F: Future<Output = io::Result<T>>,
    A: FnMut() -> F,
{
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            accepted = async { accept().await } => match accepted {
                Ok(socket) => on_accept(socket),
                Err(err) => {
                    tracing::warn!(%err, "接入 CDP 代理失败，稍后重试");
                    tokio::select! {
                        _ = &mut shutdown => break,
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    }
                }
            },
        }
    }
}

pub(super) async fn handle_conn(proxy: Arc<WebCdpProxy>, mut stream: TcpStream) {
    let Ok(Ok((raw, end))) = timeout(HTTP_READ_TIMEOUT, read_head(&mut stream)).await else {
        return;
    };
    let head = String::from_utf8_lossy(&raw[..end]);
    if is_upgrade(&head) {
        handle_ws(proxy, PrefixedStream::new(raw, stream)).await;
    } else {
        handle_http(proxy, stream, &head).await;
    }
}

fn is_upgrade(head: &str) -> bool {
    head.lines().skip(1).any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("upgrade")
                && value
                    .split(',')
                    .any(|v| v.trim().eq_ignore_ascii_case("websocket"))
        })
    })
}

async fn read_head(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<(Vec<u8>, usize)> {
    let mut raw = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    while raw.len() < MAX_HTTP_REQ_BYTES {
        let start = raw.len().saturating_sub(3);
        let limit = chunk.len().min(MAX_HTTP_REQ_BYTES - raw.len());
        let n = stream.read(&mut chunk[..limit]).await?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(offset) = raw[start..].windows(4).position(|s| s == b"\r\n\r\n") {
            return Ok((raw, start + offset + 4));
        }
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, "CDP 请求头过长"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test(start_paused = true)]
    async fn transient_accept_error_retries_and_allows_shutdown() {
        let stop = tokio::sync::Notify::new();
        let mut attempts = 0;
        let accept = || {
            attempts += 1;
            std::future::ready(if attempts == 1 {
                Err(io::ErrorKind::Interrupted.into())
            } else {
                Ok(())
            })
        };
        timeout(
            Duration::from_secs(1),
            accept_loop(stop.notified(), accept, |()| stop.notify_one()),
        )
        .await
        .unwrap();
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn fragmented_long_upgrade_and_header_limit() {
        let (mut r, mut w) = tokio::io::duplex(37);
        let req = format!(
            "GET /token/ HTTP/1.1\r\nX-Long: {}\r\nuPgRaDe:\t WeBsOcKeT\r\n\r\n",
            "a".repeat(3000)
        );
        let (read, write) = timeout(Duration::from_secs(2), async {
            tokio::join!(read_head(&mut r), w.write_all(req.as_bytes()))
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
            read_head(&mut vec![b'x'; MAX_HTTP_REQ_BYTES + 1].as_slice())
                .await
                .is_err()
        );
    }
    #[tokio::test]
    async fn prefixed_stream_replays_long_request_to_websocket_handshake() {
        use crate::workspace::WebPreviewManager;
        let (tx, _) = tokio::sync::broadcast::channel(8);
        let web = WebPreviewManager::new(std::env::temp_dir(), tx);
        let proxy = WebCdpProxy::start(web).await.unwrap();
        timeout(Duration::from_secs(3), async {
            let mut client = TcpStream::connect(proxy.addr).await.unwrap();
            // 无效令牌必须在 WebSocket 101 升级之前被 403 拒绝，且不启动真实浏览器。
            let req = format!("GET /invalid/devtools/browser/x HTTP/1.1\r\nHost: localhost\r\nX-Pad: {}\r\nUpgrade:\twebsocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n", "x".repeat(3000));
            client.write_all(req.as_bytes()).await.unwrap();
            let (raw, _) = read_head(&mut client).await.unwrap();
            assert!(raw.starts_with(b"HTTP/1.1 403"));
        }).await.unwrap();
        proxy.shutdown_handle().notify_waiters();
    }
}
