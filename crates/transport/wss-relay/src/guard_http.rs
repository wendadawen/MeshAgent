//! HTTP 请求首行/请求头有界预读、排空与预读前缀复用流（`guard` 子模块）。

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::Instant;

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
pub(crate) async fn read_request_line<S: AsyncRead + Unpin>(
    stream: &mut S,
    timeout: Duration,
) -> Result<(Vec<u8>, String), String> {
    let mut buf = Vec::with_capacity(128);
    let mut tmp = [0u8; 256];
    let deadline = tokio::time::Instant::now() + timeout;
    let mut prev_len = 0usize;
    loop {
        let search_start = prev_len.saturating_sub(1);
        if let Some(rel) = buf[search_start..].windows(2).position(|w| w == b"\r\n") {
            let pos = search_start + rel;
            if buf[..pos].iter().any(|&b| b == b'\r' || b == b'\n') {
                return Err("HTTP 首行包含非法裸 CR/LF".to_owned());
            }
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
        prev_len = buf.len();
        buf.extend_from_slice(&tmp[..n]);
    }
}

/// 在截止时间与 8 KiB 上限内将完整 HTTP 请求头读入 `prefix`，供 `/hub` 与 `/bridge` 在占用专属预握手池前先校验 `Origin` 与口令。
pub(crate) async fn read_http_headers<S: AsyncRead + Unpin>(
    stream: &mut S,
    prefix: &mut Vec<u8>,
    deadline: tokio::time::Instant,
) -> Result<usize, String> {
    let mut tmp = [0u8; 512];
    let mut prev_len = 0usize;
    loop {
        let search_start = prev_len.saturating_sub(3);
        if let Some(rel) = prefix[search_start..]
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
        {
            return Ok(search_start + rel + 4);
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
        prev_len = prefix.len();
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

/// 严格按 `\r\n` 切分请求行与请求头（拒绝裸 `\r`/`\n` 与重复 `Authorization` 头），
/// 与 `bearer_token` 的唯一头语义完全对齐。
pub(crate) fn parse_raw_auth_headers(
    header_bytes: &[u8],
) -> Result<RawAuthHeaders<'_>, &'static str> {
    let mut out = RawAuthHeaders {
        has_origin: false,
        bearer: None,
        xff: Vec::new(),
        x_real_ip: Vec::new(),
    };
    let Some(body) = header_bytes.strip_suffix(b"\r\n\r\n") else {
        return Err("HTTP 请求头缺少合法 CRLF 结束符");
    };
    let mut rest = body;
    let mut first_line = true;
    let mut seen_auth = false;
    loop {
        let (line, next) = match rest.windows(2).position(|w| w == b"\r\n") {
            Some(pos) => (&rest[..pos], Some(&rest[pos + 2..])),
            None => (rest, None),
        };
        if line.iter().any(|&b| b == b'\r' || b == b'\n') {
            return Err("HTTP 请求头包含非法裸 CR/LF");
        }
        if first_line {
            first_line = false;
        } else if let Some(colon) = line.iter().position(|&b| b == b':') {
            let name = line[..colon].trim_ascii();
            let val = line[colon + 1..].trim_ascii();
            if name.eq_ignore_ascii_case(b"origin") {
                out.has_origin = true;
            } else if name.eq_ignore_ascii_case(b"authorization") {
                if seen_auth {
                    return Err("HTTP 请求包含重复 Authorization 头");
                }
                seen_auth = true;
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
        match next {
            Some(tail) => rest = tail,
            None => break,
        }
    }
    Ok(out)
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

pub(crate) async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    let _ = mesh_transport::shared::wait_watch_true(rx).await;
}

async fn write_http_and_close(stream: &mut TcpStream, resp: &[u8], deadline: Instant) {
    let _ = tokio::time::timeout_at(deadline, async {
        if stream.write_all(resp).await.is_ok() {
            let _ = stream.shutdown().await;
        }
    })
    .await;
}

/// 在紧凑超时内吸收剩余 HTTP 请求头并回写非 WS 短响应，同时即时响应优雅停机信号。
pub(crate) async fn reply_http_non_ws(
    stream: &mut TcpStream,
    prefix: &[u8],
    resp: &[u8],
    budget: Duration,
    handshake_deadline: Instant,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    let deadline = handshake_deadline.min(Instant::now() + budget);
    tokio::select! {
        biased;
        () = wait_shutdown(shutdown_rx) => {}
        () = async {
            drain_request_headers(stream, prefix, deadline).await;
            write_http_and_close(stream, resp, deadline).await;
        } => {}
    }
}

pub(crate) async fn try_acquire_or_503(
    pool: &Arc<Semaphore>,
    stream: &mut TcpStream,
    prefix: &[u8],
    budget: Duration,
    deadline: Instant,
    shutdown_rx: &mut watch::Receiver<bool>,
    err_msg: &'static str,
) -> Result<OwnedSemaphorePermit, String> {
    match Arc::clone(pool).try_acquire_owned() {
        Ok(permit) => Ok(permit),
        Err(_) => {
            reply_http_non_ws(
                stream,
                prefix,
                b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n",
                budget,
                deadline,
                shutdown_rx,
            )
            .await;
            Err(err_msg.to_owned())
        }
    }
}
