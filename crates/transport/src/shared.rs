//! 传输层与 WSS 盲转中继共用的安全原语：读字节限额流、WebSocket 安全配置、RFC 6455 分片发送、IP 归一化与 URL 解码。

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::SinkExt;
use serde::{Deserialize, Serialize};
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, timeout_at};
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

/// 单帧（含刷出）无进展超时与整条消息的绝对上限。
pub const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
pub const WS_MESSAGE_TIMEOUT: Duration = Duration::from_secs(120);

/// 按 64 KiB 分片。每帧真正刷出后才续期，避免只向本地缓冲区排队也被当成进展。
pub async fn send_fragmented<S, E>(sink: &mut S, bytes: Bytes, first: Data) -> Result<(), E>
where
    S: SinkExt<Message, Error = E> + Unpin,
    E: From<io::Error>,
{
    send_fragmented_with_progress(sink, bytes, first, || {}).await
}

/// 按 64 KiB 分片发送，并在每片真正刷出后回调 `on_progress` 报告底层写进展。
pub async fn send_fragmented_with_progress<S, E, F>(
    sink: &mut S,
    bytes: Bytes,
    first: Data,
    on_progress: F,
) -> Result<(), E>
where
    S: SinkExt<Message, Error = E> + Unpin,
    E: From<io::Error>,
    F: FnMut(),
{
    send_with_limits(
        sink,
        bytes,
        first,
        WS_WRITE_TIMEOUT,
        WS_MESSAGE_TIMEOUT,
        on_progress,
    )
    .await
}

async fn send_with_limits<S, E, F>(
    sink: &mut S,
    mut bytes: Bytes,
    mut opcode: Data,
    step: Duration,
    total: Duration,
    mut on_progress: F,
) -> Result<(), E>
where
    S: SinkExt<Message, Error = E> + Unpin,
    E: From<io::Error>,
    F: FnMut(),
{
    let deadline = Instant::now() + total;
    // 空消息也要发送一个 FIN 帧。
    loop {
        let part = bytes.split_to(bytes.len().min(MAX_WS_FRAME_BYTES));
        let frame = Frame::message(part, OpCode::Data(opcode), bytes.is_empty());
        let until = deadline.min(Instant::now() + step);
        timeout_at(until, sink.send(Message::Frame(frame)))
            .await
            .map_err(|_| {
                let reason = if until == deadline {
                    "WebSocket 消息发送总超时"
                } else {
                    "WebSocket 单帧写入超时"
                };
                io::Error::new(io::ErrorKind::TimedOut, reason)
            })??;
        on_progress();
        if bytes.is_empty() {
            return Ok(());
        }
        opcode = Data::Continue;
    }
}

/// 将 IPv4-mapped IPv6 地址还原为纯 IPv4，其余地址保持不变。
pub fn unmap_ipv4(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// 归一化限流 IP 键：IPv4-mapped IPv6 还原为 IPv4，IPv6 按 `/64` 网段聚合以防 `/128` 轮换绕过。
pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match unmap_ipv4(ip) {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}

/// 抖动下限（千分比）：`0.75 * base`。
const JITTER_MIN_PERMILLE: u64 = 750;
/// 抖动区间宽度（千分比）：覆盖 `750..=1250`，即 `±25%`。
const JITTER_SPAN_PERMILLE: u64 = 501;
/// 递增序号确保同一纳秒内的连续采样依然分散。
static JITTER_SEQ: AtomicU64 = AtomicU64::new(0);

/// 对重连基准退避时长施加 `±25%` 随机抖动，结果严格限制在 `[0, max]` 内，防止断网恢复惊群。
pub fn jitter_backoff(base: Duration, max: Duration) -> Duration {
    let mut hasher = RandomState::new().build_hasher();
    let seq = JITTER_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    hasher.write_u64(seq);
    hasher.write_u128(nanos);
    jitter_backoff_with_sample(base, max, hasher.finish())
}

fn jitter_backoff_with_sample(base: Duration, max: Duration, sample: u64) -> Duration {
    if base.is_zero() || max.is_zero() {
        return Duration::ZERO;
    }
    let clamped = base.min(max);
    let factor = JITTER_MIN_PERMILLE + (sample % JITTER_SPAN_PERMILLE);
    let jittered_nanos = clamped.as_nanos().saturating_mul(u128::from(factor)) / 1000;
    let final_nanos = jittered_nanos.min(max.as_nanos());
    let secs = u64::try_from(final_nanos / 1_000_000_000).unwrap_or(u64::MAX);
    let subsec = u32::try_from(final_nanos % 1_000_000_000).unwrap_or(0);
    Duration::new(secs, subsec)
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

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::sink;

    #[tokio::test]
    async fn progress_renews_frame_timeout_but_not_message_deadline() {
        // 用周期性开放的写窗口模拟慢链路；整条消息跨越多个单帧预算。
        let step = Duration::from_millis(250);
        let mut window = tokio::time::interval(Duration::from_millis(50));
        window.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut sink = Box::pin(sink::unfold(window, |mut window, _: Message| async move {
            window.tick().await;
            Ok::<_, io::Error>(window)
        }));
        let bytes = Bytes::from(vec![1; MAX_WS_FRAME_BYTES * 9]);
        let start = Instant::now();
        send_with_limits(
            &mut sink,
            bytes.clone(),
            Data::Binary,
            step,
            Duration::from_secs(3),
            || {},
        )
        .await
        .expect("持续推进的分片不应超时");
        assert!(start.elapsed() > step);
        let err = send_with_limits(
            &mut sink,
            bytes,
            Data::Binary,
            step,
            Duration::from_millis(150),
            || {},
        )
        .await
        .expect_err("持续推进也有总上限");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("总超时"));
    }

    #[tokio::test]
    async fn stalled_flush_expires_with_one_frame_budget() {
        let mut sink = Box::pin(sink::unfold((), |_, _: Message| {
            std::future::pending::<io::Result<()>>()
        }));
        let err = tokio::time::timeout(
            Duration::from_secs(1),
            send_with_limits(
                &mut sink,
                Bytes::new(),
                Data::Binary,
                Duration::from_millis(10),
                WS_MESSAGE_TIMEOUT,
                || {},
            ),
        )
        .await
        .expect("未按单帧期限断开")
        .expect_err("卡死的空消息也必须超时");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("单帧"));
    }

    #[test]
    fn jitter_backoff_stays_within_bounds_and_varies() {
        let max = Duration::from_secs(30);
        let base = Duration::from_secs(4);
        assert_eq!(
            jitter_backoff_with_sample(base, max, 0),
            Duration::from_secs(3)
        );
        assert_eq!(
            jitter_backoff_with_sample(base, max, 250),
            Duration::from_secs(4)
        );
        assert_eq!(
            jitter_backoff_with_sample(base, max, 500),
            Duration::from_secs(5)
        );
        assert_eq!(
            jitter_backoff_with_sample(max, max, 0),
            Duration::from_millis(22_500)
        );
        assert_eq!(jitter_backoff_with_sample(max, max, 500), max);
        assert_eq!(jitter_backoff(Duration::ZERO, max), Duration::ZERO);
        assert_eq!(jitter_backoff(base, Duration::ZERO), Duration::ZERO);

        let mut min_d = Duration::MAX;
        let mut max_d = Duration::ZERO;
        for _ in 0..64 {
            let d = jitter_backoff(Duration::from_secs(10), max);
            assert!(d >= Duration::from_millis(7_500) && d <= Duration::from_millis(12_500));
            min_d = min_d.min(d);
            max_d = max_d.max(d);
        }
        assert!(max_d > min_d, "连续采样应产生分散抖动区间");
    }
}
