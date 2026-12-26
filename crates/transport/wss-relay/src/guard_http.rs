//! HTTP 请求首行/请求头有界预读、排空与预读前缀复用流（`guard` 子模块）。

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

const MAX_REQUEST_LINE_BYTES: usize = 2048;
/// 非 WebSocket 响应与 `/hub`/`/bridge` 预鉴权阶段最多读取的 HTTP 请求头字节上限。
pub(crate) const MAX_HTTP_HEADER_BYTES: usize = 8 * 1024;

/// 在截止时间与 8 KiB 上限内吸收完剩余 HTTP 请求头至 `\r\n\r\n`，
/// 避免直接回复并关闭套接字时因接收缓冲区仍有未读字节而触发 TCP RST。
pub(crate) async fn drain_request_headers(
    stream: &mut TcpStream,
    prefix: &[u8],
    deadline: tokio::time::Instant,
) {
    if prefix.windows(4).any(|w| w == b"\r\n\r\n") {
        return;
    }
    let mut total = prefix.len();
    let keep = prefix.len().min(3);
    let mut tail = Vec::with_capacity(keep + 512);
    tail.extend_from_slice(&prefix[prefix.len() - keep..]);
    let mut tmp = [0u8; 512];
    while total < MAX_HTTP_HEADER_BYTES {
        let max_read = (MAX_HTTP_HEADER_BYTES - total).min(tmp.len());
        let Ok(Ok(n)) = tokio::time::timeout_at(deadline, stream.read(&mut tmp[..max_read])).await
        else {
            return;
        };
        if n == 0 {
            return;
        }
        total += n;
        tail.extend_from_slice(&tmp[..n]);
        if tail.windows(4).any(|w| w == b"\r\n\r\n") {
            return;
        }
        let next_keep = tail.len().min(3);
        let drain_end = tail.len() - next_keep;
        tail.drain(..drain_end);
    }
}

/// 在限定时间与字节内完整读取 HTTP 请求首行（直到 `\r\n`），杜绝 TCP 拆包绕过路由配置选择。
pub(crate) async fn read_request_line(
    stream: &mut TcpStream,
    timeout: Duration,
) -> Result<(Vec<u8>, String), String> {
    let mut buf = Vec::with_capacity(128);
    let mut tmp = [0u8; 256];
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
            let line = std::str::from_utf8(&buf[..pos])
                .map_err(|_| "HTTP 首行包含非法 UTF-8".to_owned())?
                .to_owned();
            return Ok((buf, line));
        }
        if buf.len() >= MAX_REQUEST_LINE_BYTES {
            return Err("HTTP 首行超出安全上限".to_owned());
        }
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return Err("读取 HTTP 首行超时".to_owned());
        }
        let max_read = (MAX_REQUEST_LINE_BYTES - buf.len()).min(tmp.len());
        let n = tokio::time::timeout(remain, stream.read(&mut tmp[..max_read]))
            .await
            .map_err(|_| "读取 HTTP 首行超时".to_owned())?
            .map_err(|e| format!("读取 HTTP 首行失败: {e}"))?;
        if n == 0 {
            return Err("读取 HTTP 首行前连接关闭".to_owned());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

/// 在截止时间与 8 KiB 上限内将完整 HTTP 请求头读入 `prefix`，供 `/hub` 与 `/bridge` 在占用专属预握手池前先校验 `Origin` 与口令。
pub(crate) async fn read_http_headers(
    stream: &mut TcpStream,
    prefix: &mut Vec<u8>,
    deadline: tokio::time::Instant,
) -> Result<usize, String> {
    let mut tmp = [0u8; 512];
    loop {
        if let Some(pos) = prefix.windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok(pos + 4);
        }
        if prefix.len() >= MAX_HTTP_HEADER_BYTES {
            return Err("HTTP 请求头超出安全上限".to_owned());
        }
        let max_read = (MAX_HTTP_HEADER_BYTES - prefix.len()).min(tmp.len());
        let n = tokio::time::timeout_at(deadline, stream.read(&mut tmp[..max_read]))
            .await
            .map_err(|_| "读取 HTTP 请求头超时".to_owned())?
            .map_err(|e| format!("读取 HTTP 请求头失败: {e}"))?;
        if n == 0 {
            return Err("读取 HTTP 请求头前连接关闭".to_owned());
        }
        prefix.extend_from_slice(&tmp[..n]);
    }
}

/// 从已预读的原始 HTTP 头字节解析出预鉴权所需的最小头集合（`Origin`、`Authorization`、`XFF`、`X-Real-IP`）。
pub(crate) struct RawAuthHeaders<'a> {
    pub(crate) has_origin: bool,
    pub(crate) bearer: Option<&'a str>,
    pub(crate) xff: Vec<&'a [u8]>,
    pub(crate) x_real_ip: Vec<&'a [u8]>,
}

pub(crate) fn parse_raw_auth_headers(header_bytes: &[u8]) -> RawAuthHeaders<'_> {
    let mut out = RawAuthHeaders {
        has_origin: false,
        bearer: None,
        xff: Vec::new(),
        x_real_ip: Vec::new(),
    };
    let body = header_bytes
        .strip_suffix(b"\r\n\r\n")
        .unwrap_or(header_bytes);
    let mut lines = body.split(|&b| b == b'\n');
    let _ = lines.next(); // 跳过请求首行
    for raw_line in lines {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            continue;
        };
        let name = line[..colon].trim_ascii();
        let val = line[colon + 1..].trim_ascii();
        if name.eq_ignore_ascii_case(b"origin") {
            out.has_origin = true;
        } else if name.eq_ignore_ascii_case(b"authorization") {
            if let Ok(s) = std::str::from_utf8(val)
                && let Some(tok) = s.strip_prefix("Bearer ").filter(|v| !v.is_empty())
            {
                out.bearer = Some(tok);
            }
        } else if name.eq_ignore_ascii_case(b"x-forwarded-for") {
            out.xff.push(val);
        } else if name.eq_ignore_ascii_case(b"x-real-ip") {
            out.x_real_ip.push(val);
        }
    }
    out
}

/// 带预读前缀的异步流：用于先完整读出 HTTP 首行/请求头判断路由与鉴权，再无损交回 `tokio-tungstenite`。
pub(crate) struct PrefixedStream<S> {
    #[cfg(test)]
    pub(crate) prefix: Vec<u8>,
    #[cfg(not(test))]
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S> PrefixedStream<S> {
    pub(crate) fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self {
            prefix,
            pos: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pos < self.prefix.len() {
            let avail = &self.prefix[self.pos..];
            let n = avail.len().min(buf.remaining());
            buf.put_slice(&avail[..n]);
            self.pos += n;
            if self.pos == self.prefix.len() {
                self.prefix.clear();
                self.prefix.shrink_to_fit();
                self.pos = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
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
