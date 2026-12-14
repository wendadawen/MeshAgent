//! 传输层与 WSS 盲转中继共用的安全原语：读字节限额流、WebSocket 安全配置、RFC 6455 分片发送、IP 归一化与 URL 解码。

use std::io;
use std::net::{IpAddr, Ipv6Addr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::SinkExt;
use serde::{Deserialize, Serialize};
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
use tokio_tungstenite::tungstenite::{Bytes, Message};

/// `/hub` 控制通道下行通知。原有 `accept` 保持原样，`unlock_ack` 仅在解除读限额后确认成功。
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayControlNotice {
    Accept { conn_id: String },
    UnlockAck { conn_id: String, ok: bool },
}

/// 已认证 Hub 经 `/hub` 发送的控制指令。
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubCommand {
    Unlock { conn_id: String },
}

/// 完整消息最大字节数（覆盖 32 MiB 明文与 Noise 分片开销）。
pub const MAX_WS_MESSAGE_BYTES: usize = 36 * 1024 * 1024;
/// 单 WebSocket 帧硬上限（64 KiB）：封死解析 14 字节帧头即预分配 36 MiB 的内存放大攻击。
pub const MAX_WS_FRAME_BYTES: usize = 64 * 1024;
/// 控制通道（中继 `/hub`）单帧上限，仅承载几十字节 JSON 通知。
pub const CONTROL_WS_MESSAGE_BYTES: usize = 16 * 1024;

/// 业务数据通道 WebSocket 安全配置（单帧 64 KiB + 单消息 36 MiB）。
pub fn ws_config() -> WebSocketConfig {
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(MAX_WS_MESSAGE_BYTES);
    cfg.max_frame_size = Some(MAX_WS_FRAME_BYTES);
    cfg.max_write_buffer_size = MAX_WS_MESSAGE_BYTES;
    cfg
}

/// 控制通道 WebSocket 安全配置（紧凑 16 KiB 上限）。
pub fn control_ws_config() -> WebSocketConfig {
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(CONTROL_WS_MESSAGE_BYTES);
    cfg.max_frame_size = Some(CONTROL_WS_MESSAGE_BYTES);
    cfg.write_buffer_size = 16 * 1024;
    cfg.max_write_buffer_size = 64 * 1024;
    cfg
}

/// 为长连接 TCP 套接字启用低延迟与保活探测（Linux 附加 30 秒发包确认超时，及时回收半死僵尸连接）。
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
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "握手或鉴权前读取字节数超出安全上限",
            )));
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

/// 按 `MAX_WS_FRAME_BYTES` 标准 RFC 6455 分片发送数据消息，与对端 64 KiB 单帧上限严格对齐。
pub async fn send_fragmented<S, E>(sink: &mut S, bytes: Bytes, first: Data) -> Result<(), E>
where
    S: SinkExt<Message, Error = E> + Unpin,
{
    let total = bytes.len();
    let mut offset = 0usize;
    while offset < total {
        let end = (offset + MAX_WS_FRAME_BYTES).min(total);
        let opcode = if offset == 0 {
            OpCode::Data(first)
        } else {
            OpCode::Data(Data::Continue)
        };
        let frame = Frame::message(bytes.slice(offset..end), opcode, end == total);
        sink.feed(Message::Frame(frame)).await?;
        offset = end;
    }
    sink.flush().await
}

/// 归一化限流 IP 键：IPv4-mapped IPv6 还原为 IPv4，IPv6 按 `/64` 网段聚合以防 `/128` 轮换绕过。
pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return IpAddr::V4(mapped);
            }
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}

/// 百分比解码查询参数片段（兼容 `%XX` 十六进制字节）。
pub fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
