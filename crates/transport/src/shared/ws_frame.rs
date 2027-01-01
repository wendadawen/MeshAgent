//! WebSocket 安全配置、单帧 64 KiB 硬上限与 RFC 6455 分片限时发送。

use std::io;
use std::time::Duration;

use futures_util::SinkExt;
use tokio::time::{Instant, timeout_at};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
use tokio_tungstenite::tungstenite::{Bytes, Message};

/// 完整消息最大字节数（覆盖 32 MiB 明文与 Noise 分片开销）。
pub const MAX_WS_MESSAGE_BYTES: usize = 36 * 1024 * 1024;
/// 单 WebSocket 帧硬上限（64 KiB）：封死解析 14 字节帧头即预分配 36 MiB 的内存放大攻击。
pub const MAX_WS_FRAME_BYTES: usize = 64 * 1024;
/// 业务数据通道写缓冲自动刷出阈值（64 KiB，对齐单帧上限）与硬上限（256 KiB）。
/// 所有数据消息经 `send_fragmented` 拆为 ≤ 64 KiB 分片逐片刷出，合法大帧绝不触发 `WriteBufferFull`，
/// 同时将单连接写缓冲上限由 36 MiB 收紧 144 倍，防止慢连接放大中继内存。
const DATA_WRITE_BUFFER_BYTES: usize = 64 * 1024;
const DATA_MAX_WRITE_BUFFER_BYTES: usize = 256 * 1024;
/// 控制通道（中继 `/hub`）单帧上限，仅承载几十字节 JSON 通知。
pub const CONTROL_WS_MESSAGE_BYTES: usize = 16 * 1024;

/// 单帧（含刷出）无进展超时与整条消息的绝对上限。
pub const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
pub const WS_MESSAGE_TIMEOUT: Duration = Duration::from_secs(120);

/// 业务数据通道 WebSocket 安全配置（单帧 64 KiB + 单消息 36 MiB + 256 KiB 紧凑写缓冲上限）。
pub fn ws_config() -> WebSocketConfig {
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(MAX_WS_MESSAGE_BYTES);
    cfg.max_frame_size = Some(MAX_WS_FRAME_BYTES);
    cfg.write_buffer_size = DATA_WRITE_BUFFER_BYTES;
    cfg.max_write_buffer_size = DATA_MAX_WRITE_BUFFER_BYTES;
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

/// 按 64 KiB 分片。每帧真正刷出后才续期，避免只向本地缓冲区排队也被当成进展。
pub async fn send_fragmented<S, E>(sink: &mut S, bytes: Bytes, first: Data) -> Result<(), E>
where
    S: SinkExt<Message, Error = E> + Unpin,
    E: From<io::Error>,
{
    send_fragmented_with_progress(sink, bytes, first, || {}).await
}

/// 按 64 KiB 分片发送，并在每片真正刷出后回调 `on_progress` 报告底层写进展。
pub(crate) async fn send_fragmented_with_progress<S, E, F>(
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

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::sink;

    #[tokio::test(start_paused = true)]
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

    #[tokio::test(start_paused = true)]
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

    #[tokio::test]
    async fn tight_ws_config_transfers_4mib_bidirectionally_without_write_buffer_full() {
        use futures_util::StreamExt;
        use tokio_tungstenite::WebSocketStream;
        use tokio_tungstenite::tungstenite::protocol::Role;

        let cfg = ws_config();
        assert_eq!(cfg.write_buffer_size, DATA_WRITE_BUFFER_BYTES);
        assert_eq!(cfg.max_write_buffer_size, DATA_MAX_WRITE_BUFFER_BYTES);
        assert_eq!(cfg.max_frame_size, Some(MAX_WS_FRAME_BYTES));
        assert_eq!(cfg.max_message_size, Some(MAX_WS_MESSAGE_BYTES));

        // 刻意使用较小的 16 KiB 双向内存管道迫使写端高频背压刷出，验证 4 MiB 分片传输绝不触发 WriteBufferFull。
        let (a_io, b_io) = tokio::io::duplex(16 * 1024);
        let a_ws = WebSocketStream::from_raw_socket(a_io, Role::Client, Some(ws_config())).await;
        let b_ws = WebSocketStream::from_raw_socket(b_io, Role::Server, Some(ws_config())).await;
        let (mut a_tx, mut a_rx) = a_ws.split();
        let (mut b_tx, mut b_rx) = b_ws.split();

        let payload_a = Bytes::from(vec![0x3Au8; 4 * 1024 * 1024 + 19]);
        let payload_b = Bytes::from(vec![0xC5u8; 4 * 1024 * 1024 + 31]);

        let send_a = send_fragmented(&mut a_tx, payload_a.clone(), Data::Binary);
        let send_b = send_fragmented(&mut b_tx, payload_b.clone(), Data::Binary);
        let recv_a = async {
            match a_rx.next().await {
                Some(Ok(Message::Binary(data))) => data,
                other => panic!("期望收到 B->A 4 MiB 二进制消息，实际: {other:?}"),
            }
        };
        let recv_b = async {
            match b_rx.next().await {
                Some(Ok(Message::Binary(data))) => data,
                other => panic!("期望收到 A->B 4 MiB 二进制消息，实际: {other:?}"),
            }
        };

        let (sa, sb, got_a, got_b) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(send_a, send_b, recv_a, recv_b)
        })
        .await
        .expect("4 MiB 双向分片传输超时");
        sa.expect("A->B 4 MiB 分片发送不得报 WriteBufferFull");
        sb.expect("B->A 4 MiB 分片发送不得报 WriteBufferFull");
        assert_eq!(got_b, payload_a);
        assert_eq!(got_a, payload_b);
    }
}
