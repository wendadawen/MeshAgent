//! TCP 接入重试、长连接保活探测与预认证读字节限额流。

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

use super::defer_close::find_http_header_end;

/// 接入暂时失败时逐步延长重试间隔，避免文件描述符耗尽等持续故障触发忙循环。
pub async fn accept_tcp(listener: &TcpListener) -> (TcpStream, SocketAddr) {
    let mut backoff = Duration::from_millis(50);
    loop {
        match listener.accept().await {
            Ok(pair) => return pair,
            Err(err) => {
                tracing::warn!(error = %err, ?backoff, "TCP 接入失败，稍后重试");
                tokio::time::sleep_until(Instant::now() + backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(1));
            }
        }
    }
}

/// 为长连接 TCP 套接字启用低延迟与保活探测（Linux/Android 附加 30 秒发包确认超时，及时回收半死僵尸连接）。
pub fn configure_tcp_keepalive(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let sock = SockRef::from(stream);
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(10));
    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "android",
        target_os = "ios",
        target_os = "freebsd"
    ))]
    let keepalive = keepalive.with_retries(3);
    let _ = sock.set_tcp_keepalive(&keepalive);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let _ = sock.set_tcp_user_timeout(Some(Duration::from_secs(30)));
}

/// 读字节限额流：在握手/鉴权完成前限制底层累计读入字节，配合 64 KiB 单帧上限双重防内存放大。
pub struct LimitedStream<S> {
    inner: S,
    budget: Arc<AtomicUsize>,
}

impl<S> LimitedStream<S> {
    pub fn new(inner: S, initial_limit: usize) -> (Self, Arc<AtomicUsize>) {
        let budget = Arc::new(AtomicUsize::new(initial_limit));
        (
            Self {
                inner,
                budget: Arc::clone(&budget),
            },
            budget,
        )
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for LimitedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let remaining = self.budget.load(Ordering::Acquire);
        if remaining == usize::MAX {
            return Pin::new(&mut self.inner).poll_read(cx, buf);
        }
        if remaining == 0 {
            if buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            // 限额耗尽时先探测 1 字节，避免恰好读满后正常 EOF 误报超限。
            let mut probe_byte = [0u8; 1];
            let mut probe = ReadBuf::new(&mut probe_byte);
            return match Pin::new(&mut self.inner).poll_read(cx, &mut probe) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                Poll::Ready(Ok(())) => {
                    if probe.filled().is_empty() {
                        Poll::Ready(Ok(()))
                    } else if self.budget.load(Ordering::Acquire) == usize::MAX {
                        buf.put_slice(probe.filled());
                        Poll::Ready(Ok(()))
                    } else {
                        Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "握手或鉴权前读取字节数超出安全上限",
                        )))
                    }
                }
            };
        }
        let max_take = buf.remaining().min(remaining);
        let slice = buf.initialize_unfilled_to(max_take);
        let mut sub = ReadBuf::new(slice);
        match Pin::new(&mut self.inner).poll_read(cx, &mut sub) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => {
                let n = sub.filled().len();
                buf.advance(n);
                let mut cur = self.budget.load(Ordering::Acquire);
                while cur != usize::MAX {
                    let next = cur.saturating_sub(n);
                    match self.budget.compare_exchange_weak(
                        cur,
                        next,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => break,
                        Err(actual) => cur = actual,
                    }
                }
                Poll::Ready(Ok(()))
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for LimitedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 惰性分配的入站读缓冲：合并 HTTP 握手粘包暂存与激活后的批量读入（零 `unsafe`），
/// 供 `DeferCloseStream` 与 `FrameGate` 共用以消除逐帧多次 `read()` 系统调用。
pub struct FrameReadBuf {
    stash: Vec<u8>,
    stash_pos: usize,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    cap: usize,
}

impl FrameReadBuf {
    pub fn new(cap: usize) -> Self {
        Self {
            stash: Vec::new(),
            stash_pos: 0,
            buf: Vec::new(),
            pos: 0,
            len: 0,
            cap: cap.max(1024),
        }
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    pub fn save_stash(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.stash.clear();
        self.stash.extend_from_slice(bytes);
        self.stash_pos = 0;
    }

    pub fn has_buffered(&self) -> bool {
        self.stash_pos < self.stash.len() || self.pos < self.len
    }

    fn take_slice(&mut self, max: usize) -> &[u8] {
        if self.stash_pos < self.stash.len() {
            let end = (self.stash_pos + max).min(self.stash.len());
            &self.stash[self.stash_pos..end]
        } else if self.pos < self.len {
            let end = (self.pos + max).min(self.len);
            &self.buf[self.pos..end]
        } else {
            &[]
        }
    }

    fn advance(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        if self.stash_pos < self.stash.len() {
            self.stash_pos += n;
            if self.stash_pos >= self.stash.len() {
                self.stash.clear();
                self.stash.shrink_to_fit();
                self.stash_pos = 0;
            }
        } else {
            self.pos += n;
            if self.pos >= self.len {
                self.pos = 0;
                self.len = 0;
            }
        }
    }

    /// 从暂存或内部读缓冲拷贝最多 `dst.len()` 字节，返回拷贝字节数（零系统调用）。
    pub fn take_into(&mut self, dst: &mut [u8]) -> usize {
        if dst.is_empty() {
            return 0;
        }
        let src = self.take_slice(dst.len());
        let n = src.len();
        if n > 0 {
            dst[..n].copy_from_slice(src);
            self.advance(n);
        }
        n
    }

    /// 从暂存或内部读缓冲向 `out` 拷贝最多 `max` 字节，返回拷贝字节数（零系统调用）。
    pub fn take_into_read_buf(&mut self, out: &mut ReadBuf<'_>, max: usize) -> usize {
        let limit = max.min(out.remaining());
        if limit == 0 {
            return 0;
        }
        let src = self.take_slice(limit);
        let n = src.len();
        if n > 0 {
            out.put_slice(src);
            self.advance(n);
        }
        n
    }

    /// 优先消耗握手暂存，耗尽后直接读取底层流（不分配内部读缓冲）。
    pub fn poll_passthrough<S: AsyncRead + Unpin>(
        &mut self,
        inner: &mut S,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<usize>> {
        let n = self.take_into_read_buf(out, out.remaining());
        if n > 0 {
            return Poll::Ready(Ok(n));
        }
        let before = out.filled().len();
        match Pin::new(inner).poll_read(cx, out) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => Poll::Ready(Ok(out.filled().len() - before)),
        }
    }

    /// 内部缓冲为空时调用一次底层 `poll_read` 批量填充至多 `cap` 字节；首次调用时惰性分配。
    pub fn poll_refill<S: AsyncRead + Unpin>(
        &mut self,
        inner: &mut S,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<usize>> {
        if self.buf.is_empty() {
            self.buf.resize(self.cap, 0);
        }
        let mut sub = ReadBuf::new(&mut self.buf);
        match Pin::new(inner).poll_read(cx, &mut sub) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => {
                let n = sub.filled().len();
                self.pos = 0;
                self.len = n;
                Poll::Ready(Ok(n))
            }
        }
    }

    /// HTTP 升级握手阶段按 `\r\n\r\n` 精确截断响应/请求头，并将粘连的后续 WS 字节存入暂存。
    /// 返回 `(读入字节数, 是否已遇到 \r\n\r\n)`。
    pub fn poll_http_handshake<S: AsyncRead + Unpin>(
        &mut self,
        inner: &mut S,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
        tail: &mut [u8; 3],
        tail_len: &mut usize,
    ) -> Poll<io::Result<(usize, bool)>> {
        let mut tmp = [0u8; 1024];
        let cap = tmp.len().min(out.remaining());
        let mut sub = ReadBuf::new(&mut tmp[..cap]);
        let n = match Pin::new(inner).poll_read(cx, &mut sub) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => sub.filled().len(),
        };
        if n == 0 {
            return Poll::Ready(Ok((0, false)));
        }
        let chunk = &tmp[..n];
        if let Some(end) = find_http_header_end(tail, *tail_len, chunk) {
            out.put_slice(&chunk[..end]);
            self.save_stash(&chunk[end..]);
            return Poll::Ready(Ok((n, true)));
        }
        out.put_slice(chunk);
        let mut merged = [0u8; 1027];
        let tl = *tail_len;
        merged[..tl].copy_from_slice(&tail[..tl]);
        merged[tl..tl + n].copy_from_slice(chunk);
        let total = tl + n;
        let keep = total.min(3);
        tail[..keep].copy_from_slice(&merged[total - keep..total]);
        *tail_len = keep;
        Poll::Ready(Ok((n, false)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn limited_stream_allows_exact_limit_eof_and_rejects_extra_byte() {
        let (mut writer, reader) = tokio::io::duplex(64);
        let (mut limited, _budget) = LimitedStream::new(reader, 8);
        writer.write_all(b"12345678").await.expect("write exact");
        drop(writer);
        let mut out = Vec::new();
        limited
            .read_to_end(&mut out)
            .await
            .expect("恰好读满限额后的正常 EOF 不应报错");
        assert_eq!(out, b"12345678");

        let (mut writer2, reader2) = tokio::io::duplex(64);
        let (mut limited2, _budget2) = LimitedStream::new(reader2, 8);
        writer2.write_all(b"123456789").await.expect("write over");
        drop(writer2);
        let mut out2 = Vec::new();
        let err = limited2
            .read_to_end(&mut out2)
            .await
            .expect_err("超出限额 1 字节必须报错");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn limited_stream_returns_probed_byte_after_concurrent_unlock() {
        let (mut writer, reader) = tokio::io::duplex(64);
        let (mut limited, budget) = LimitedStream::new(reader, 4);
        writer.write_all(b"abcd").await.expect("write 4");
        let mut first = [0u8; 4];
        limited.read_exact(&mut first).await.expect("read exact");
        assert_eq!(&first, b"abcd");

        // 限额归零后模拟并发解锁再读，确认不丢字节也不误报错。
        budget.store(usize::MAX, Ordering::Release);
        writer.write_all(b"ef").await.expect("write more");
        drop(writer);
        let mut rest = Vec::new();
        limited.read_to_end(&mut rest).await.expect("unlock read");
        assert_eq!(rest, b"ef");
    }
}
