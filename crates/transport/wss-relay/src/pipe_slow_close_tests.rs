//! 双向并发慢写（>2s）优雅半关闭尾帧冲刷回归测试。

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures_util::{SinkExt, StreamExt};
use mesh_transport::shared::{
    DeferCloseStream, MAX_WS_FRAME_BYTES, MAX_WS_MESSAGE_BYTES, send_fragmented,
};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf, duplex};
use tokio::sync::{Notify, watch};
use tokio::time::{
    Duration, Instant, Interval, MissedTickBehavior, interval, interval_at, timeout,
};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Bytes;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::protocol::frame::coding::Data;

use super::*;

struct ThrottledWriteStream {
    inner: DuplexStream,
    tick: Interval,
    chunk_bytes: usize,
    bytes_in_window: usize,
    total_written: usize,
    throttle_until: usize,
    first_write_notify: Option<Arc<Notify>>,
}

impl AsyncRead for ThrottledWriteStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for ThrottledWriteStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.total_written < self.throttle_until && self.bytes_in_window >= self.chunk_bytes {
            match self.tick.poll_tick(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(_) => self.bytes_in_window = 0,
            }
        }
        let max_len = if self.total_written < self.throttle_until {
            (self.chunk_bytes - self.bytes_in_window).max(1)
        } else {
            buf.len()
        };
        let slice = &buf[..buf.len().min(max_len)];
        let res = Pin::new(&mut self.inner).poll_write(cx, slice);
        if let Poll::Ready(Ok(n)) = res
            && n > 0
        {
            self.total_written += n;
            self.bytes_in_window += n;
            if let Some(notify) = self.first_write_notify.take() {
                notify.notify_waiters();
            }
        }
        res
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn bidirectional_concurrent_slow_write_over_2s_drains_tail_without_truncation() {
    const TAIL_BYTES: usize = 384 * 1024;
    let first_hub_write = Arc::new(Notify::new());
    let (link_io, left_raw) = duplex(128 * 1024);
    let (hub_io, right_raw) = duplex(128 * 1024);
    let quota = InflightQuota::default();
    let initial = quota.available_global();

    let mut tick = interval_at(
        Instant::now() + Duration::from_millis(450),
        Duration::from_millis(450),
    );
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let right_slow = ThrottledWriteStream {
        inner: right_raw,
        tick,
        chunk_bytes: 64 * 1024,
        bytes_in_window: 0,
        total_written: 0,
        throttle_until: TAIL_BYTES,
        first_write_notify: Some(Arc::clone(&first_hub_write)),
    };

    let left_passthrough = ThrottledWriteStream {
        inner: left_raw,
        tick: interval(Duration::from_millis(450)),
        chunk_bytes: 64 * 1024,
        bytes_in_window: 0,
        total_written: 0,
        throttle_until: 0,
        first_write_notify: None,
    };
    let (left_gate, link_handle) = FrameGate::data(
        left_passthrough,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
    );
    let link_defer = link_handle.defer_close();
    let left_defer = DeferCloseStream::with_control(
        left_gate.skip_handshake_for_test(),
        link_defer.clone(),
        true,
    );
    let left = WebSocketStream::from_raw_socket(left_defer, Role::Server, None).await;
    let (right_gate, hub_handle) = FrameGate::data(
        right_slow,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
    );
    let right_defer = DeferCloseStream::with_control(
        right_gate.skip_handshake_for_test(),
        hub_handle.defer_close(),
        true,
    );
    let right = WebSocketStream::from_raw_socket(right_defer, Role::Server, None).await;
    let link = WebSocketStream::from_raw_socket(link_io, Role::Client, None).await;
    let hub = WebSocketStream::from_raw_socket(hub_io, Role::Client, None).await;
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);

    let started = Instant::now();
    let bridge = tokio::spawn(pipe_bidirectional_gated(
        left,
        right,
        Vec::new(),
        quota.clone(),
        shutdown_rx,
        link_handle,
        hub_handle,
    ));

    let (mut link_tx, mut link_rx) = link.split();
    let (mut hub_tx, mut hub_rx) = hub.split();
    let payload = Bytes::from(vec![0x6Bu8; TAIL_BYTES]);
    let expected = payload.clone();

    let send_link = tokio::spawn(async move {
        send_fragmented(&mut link_tx, payload, Data::Binary)
            .await
            .expect("link send tail");
        link_tx.close().await.expect("link close");
    });

    let hub_recv = tokio::spawn(async move {
        let mut got_data = None;
        let mut got_close = false;
        while let Some(item) = hub_rx.next().await {
            match item.expect("hub rx ok") {
                Message::Binary(b) => got_data = Some(b),
                Message::Close(_) => {
                    got_close = true;
                    break;
                }
                Message::Ping(d) => {
                    let _ = d;
                }
                _ => {}
            }
        }
        (got_data, got_close)
    });

    // 等 to_hub 真正开始慢写尾帧且 Link 的 Close 已被 DeferCloseStream 置位后，
    // Hub 再发下行帧迫使 to_link 确定性走入 try_enter_send() == None 分支。
    timeout(Duration::from_secs(2), first_hub_write.notified())
        .await
        .expect("等待 to_hub 开始慢写超时");
    timeout(Duration::from_secs(2), async {
        while !link_defer.is_peer_closing() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("等待 Link 被动 Close 标记置位超时");
    hub_tx
        .send(Message::text("late-from-hub"))
        .await
        .expect("hub send late frame");

    let mut link_got_close = false;
    timeout(Duration::from_secs(8), async {
        while let Some(item) = link_rx.next().await {
            if matches!(item.expect("link rx ok"), Message::Close(_)) {
                link_got_close = true;
                break;
            }
        }
    })
    .await
    .expect("等待 Link 收到优雅 Close 超时");

    let (hub_data, hub_got_close) = timeout(Duration::from_secs(8), hub_recv)
        .await
        .expect("等待 Hub 收齐尾帧与 Close 超时")
        .expect("join hub_recv");
    timeout(Duration::from_secs(2), send_link)
        .await
        .expect("send_link timeout")
        .expect("join send_link");
    let end = timeout(Duration::from_secs(2), bridge)
        .await
        .expect("bridge exit timeout")
        .expect("join bridge");

    assert!(
        started.elapsed() >= Duration::from_millis(2100),
        "测试必须真实跨越旧的 2s peer_closed 截断窗口，实际耗时: {:?}",
        started.elapsed()
    );
    assert_eq!(hub_data, Some(expected), "反向尾帧不得在 2s 后被截断");
    assert!(hub_got_close, "Hub 端必须收到优雅 Close");
    assert!(link_got_close, "Link 端必须收到优雅 Close");
    assert_eq!(end.reason, "link_close");
    assert_eq!(end.to_hub, TAIL_BYTES as u64);
    assert_eq!(quota.available_global(), initial);
}
