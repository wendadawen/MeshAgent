//! 中继尾帧优雅冲刷、全局配额耗尽下 Close/EOF 透传、双向 PauseGuard 死链回收与停机/半关闭在途保护测试。

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures_util::{StreamExt, sink, stream};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf, duplex};
use tokio::sync::{Notify, watch};
use tokio::time::{Duration, Instant, interval, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::*;

async fn pair() -> (WebSocketStream<DuplexStream>, WebSocketStream<DuplexStream>) {
    let (client, relay) = duplex(1024);
    (
        WebSocketStream::from_raw_socket(client, Role::Client, None).await,
        WebSocketStream::from_raw_socket(relay, Role::Server, None).await,
    )
}

struct NotifyOnFirstWrite {
    inner: DuplexStream,
    notified: bool,
    notify: Arc<Notify>,
}

impl AsyncRead for NotifyOnFirstWrite {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for NotifyOnFirstWrite {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let res = Pin::new(&mut self.inner).poll_write(cx, buf);
        if matches!(res, Poll::Ready(Ok(n)) if n > 0) && !self.notified {
            self.notified = true;
            self.notify.notify_waiters();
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

#[tokio::test(start_paused = true)]
async fn graceful_close_drains_tail_frame_beyond_2s_without_silent_drop() {
    let src_seen = AtomicBool::new(false);
    let dst_seen = AtomicBool::new(false);
    let src_paused = AtomicBool::new(false);
    let dst_paused = AtomicBool::new(false);
    let writing = AtomicBool::new(false);
    let write_notify = Notify::new();
    let peer_writing = AtomicBool::new(false);
    let peer_write_notify = Notify::new();
    let forwarded = AtomicU64::new(0);
    let (_peer_tx, peer_rx) = watch::channel(false);
    let ctx = PumpContext {
        direction: "link→hub",
        src_seen: &src_seen,
        dst_seen: &dst_seen,
        src_read_paused: &src_paused,
        dst_read_paused: &dst_paused,
        writing: &writing,
        write_notify: &write_notify,
        peer_writing: &peer_writing,
        peer_write_notify: &peer_write_notify,
        forwarded_bytes: &forwarded,
        timing: BridgeTiming::default(),
        quota: InflightQuota::default(),
        gate_handle: None,
        dst_gate_handle: None,
        dst_defer_close: None,
        shutdown: None,
        peer_closed: peer_rx,
    };

    // 发送 384 KiB（6 片 × 64 KiB）后立即收到优雅 Close；每片写窗口周期 400ms，总耗时约 2.4s (> 2s)。
    let payload = vec![0x5Eu8; 6 * 64 * 1024];
    let expected_bytes = payload.len() as u64;
    let reader = stream::iter(vec![
        Ok::<_, WsError>(Message::binary(payload)),
        Ok(Message::Close(None)),
    ]);
    let mut tick = interval(Duration::from_millis(400));
    tick.reset();
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut written_frames = 0usize;
    let mut writer = Box::pin(sink::unfold(
        (&mut tick, &mut written_frames),
        |(t, count), _msg: Message| async move {
            t.tick().await;
            *count += 1;
            Ok::<_, WsError>((t, count))
        },
    ));

    let started = Instant::now();
    let reason = timeout(Duration::from_secs(6), pump(reader, &mut writer, ctx))
        .await
        .expect("慢尾帧冲刷超时");
    drop(writer);
    assert!(
        started.elapsed() >= Duration::from_millis(2000),
        "虚拟时钟应跨越旧的 2s 截断窗口，实际耗时: {:?}",
        started.elapsed()
    );
    assert_eq!(reason, "link_close");
    assert_eq!(forwarded.load(Ordering::Relaxed), expected_bytes);
    assert_eq!(written_frames, 6);
}

#[tokio::test]
async fn graceful_close_with_failed_tail_flush_reports_write_error() {
    let src_seen = AtomicBool::new(false);
    let dst_seen = AtomicBool::new(false);
    let src_paused = AtomicBool::new(false);
    let dst_paused = AtomicBool::new(false);
    let writing = AtomicBool::new(false);
    let write_notify = Notify::new();
    let peer_writing = AtomicBool::new(false);
    let peer_write_notify = Notify::new();
    let forwarded = AtomicU64::new(0);
    let (_peer_tx, peer_rx) = watch::channel(false);
    let ctx = PumpContext {
        direction: "link→hub",
        src_seen: &src_seen,
        dst_seen: &dst_seen,
        src_read_paused: &src_paused,
        dst_read_paused: &dst_paused,
        writing: &writing,
        write_notify: &write_notify,
        peer_writing: &peer_writing,
        peer_write_notify: &peer_write_notify,
        forwarded_bytes: &forwarded,
        timing: BridgeTiming::default(),
        quota: InflightQuota::default(),
        gate_handle: None,
        dst_gate_handle: None,
        dst_defer_close: None,
        shutdown: None,
        peer_closed: peer_rx,
    };

    let reader = stream::iter(vec![
        Ok::<_, WsError>(Message::binary(vec![1u8; 64 * 1024])),
        Ok(Message::Close(None)),
    ]);
    let write_started = Arc::new(Notify::new());
    let started_clone = Arc::clone(&write_started);
    let mut writer = Box::pin(sink::unfold((), move |(), _: Message| {
        let s = Arc::clone(&started_clone);
        async move {
            s.notify_waiters();
            Err::<(), _>(WsError::Io(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "tail broken pipe",
            )))
        }
    }));

    let reason = pump(reader, &mut writer, ctx).await;
    assert_eq!(
        reason, "hub_write_error",
        "尾帧冲刷失败不得伪报优雅 link_close"
    );
    assert_eq!(forwarded.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn global_quota_exhaustion_does_not_freeze_idle_bridge_eof_propagation() {
    let quota = InflightQuota::new(64 * 1024, 32 * 1024);
    let held = quota.try_acquire(64 * 1024).expect("占满全局配额");
    assert_eq!(quota.available_global(), 0);

    let (mut link, left) = pair().await;
    let (mut hub, right) = pair().await;
    let bridge = tokio::spawn(pipe_bidirectional_with_quota(
        left,
        right,
        Vec::new(),
        BridgeTiming::default(),
        quota.clone(),
    ));

    // 全局配额为 0 时，空闲健康桥接收到 Close 必须立即传播到对端并释放槽位。
    link.close(None).await.expect("link close");
    let got_close = timeout(Duration::from_secs(1), hub.next())
        .await
        .expect("配额耗尽不应冻结空闲桥接的 Close 传播")
        .expect("close frame")
        .expect("ok");
    assert!(matches!(got_close, Message::Close(_)));

    let end = timeout(Duration::from_secs(1), bridge)
        .await
        .expect("桥接退出超时")
        .expect("join");
    assert_eq!(end.reason, "link_close");
    drop(held);
    assert_eq!(quota.available_global(), 64 * 1024);
}

#[tokio::test]
async fn mutual_pause_resumes_ping_and_reaps_dead_bridge() {
    let src_seen = AtomicBool::new(false);
    let dst_seen = AtomicBool::new(false);
    let src_paused = AtomicBool::new(true);
    let dst_paused = AtomicBool::new(true);
    let writing = AtomicBool::new(false);
    let write_notify = Notify::new();
    let peer_writing = AtomicBool::new(false);
    let peer_write_notify = Notify::new();
    let forwarded = AtomicU64::new(0);
    let (_peer_tx, peer_rx) = watch::channel(false);
    let timing = BridgeTiming {
        ping_interval: Duration::from_millis(10),
        max_missed_pongs: 1,
        paused_tick_tx: None,
    };
    let ctx = PumpContext {
        direction: "hub→link",
        src_seen: &src_seen,
        dst_seen: &dst_seen,
        src_read_paused: &src_paused,
        dst_read_paused: &dst_paused,
        writing: &writing,
        write_notify: &write_notify,
        peer_writing: &peer_writing,
        peer_write_notify: &peer_write_notify,
        forwarded_bytes: &forwarded,
        timing,
        quota: InflightQuota::default(),
        gate_handle: None,
        dst_gate_handle: None,
        dst_defer_close: None,
        shutdown: None,
        peer_closed: peer_rx,
    };

    let mut pings = 0usize;
    let mut writer = Box::pin(sink::unfold(&mut pings, |count, msg: Message| {
        if matches!(msg, Message::Ping(_)) {
            *count += 1;
        }
        std::future::ready(Ok::<_, WsError>(count))
    }));
    let mut missed = 0u8;
    assert_eq!(on_ping_tick(&mut writer, &ctx, &mut missed).await, None);
    assert_eq!(missed, 1);
    assert_eq!(
        on_ping_tick(&mut writer, &ctx, &mut missed).await,
        Some("link_ping_timeout")
    );
    assert_eq!(pings, 1);
}

#[tokio::test(start_paused = true)]
async fn quota_wait_propagates_link_close_immediately_without_hanging() {
    let quota = InflightQuota::new(64 * 1024, 32 * 1024);
    let held = quota.try_acquire(64 * 1024).expect("占满全局配额");

    let (mut link, left) = pair().await;
    let (mut hub, right) = pair().await;
    let bridge = tokio::spawn(pipe_bidirectional_with_quota(
        left,
        right,
        Vec::new(),
        BridgeTiming::default(),
        quota.clone(),
    ));

    link.send(Message::binary(vec![0x42u8; 1024]))
        .await
        .expect("send msg");
    link.close(None).await.expect("link close");

    let started = Instant::now();
    let got = timeout(Duration::from_secs(1), hub.next())
        .await
        .expect("配额耗尽等待期间 Link 关闭必须在 1s 内传播给 Hub")
        .expect("close frame")
        .expect("ok");
    assert!(matches!(got, Message::Close(_)));
    let end = timeout(Duration::from_secs(1), bridge)
        .await
        .expect("桥接退出超时")
        .expect("join");
    assert_eq!(end.reason, "link_close");
    assert!(started.elapsed() < Duration::from_secs(1));
    drop(held);
    assert_eq!(quota.available_global(), 64 * 1024);
}

#[tokio::test]
async fn half_close_drains_reverse_in_flight_large_frame() {
    use mesh_transport::shared::{MAX_WS_FRAME_BYTES, MAX_WS_MESSAGE_BYTES, send_fragmented};
    use tokio_tungstenite::tungstenite::Bytes;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::Data;

    let first_write = Arc::new(Notify::new());
    let (link_io, left_raw) = duplex(1024);
    let (hub_io, right_raw) = duplex(1024);
    let quota = InflightQuota::default();
    let link = WebSocketStream::from_raw_socket(link_io, Role::Client, None).await;
    let left_wrapped = NotifyOnFirstWrite {
        inner: left_raw,
        notified: false,
        notify: Arc::clone(&first_write),
    };
    let (left_gate, link_handle) = FrameGate::data(
        left_wrapped,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
    );
    let left_defer = mesh_transport::shared::DeferCloseStream::with_control(
        left_gate.skip_handshake_for_test(),
        link_handle.defer_close(),
        true,
    );
    let left = WebSocketStream::from_raw_socket(left_defer, Role::Server, None).await;
    let mut hub = WebSocketStream::from_raw_socket(hub_io, Role::Client, None).await;
    let right_wrapped = NotifyOnFirstWrite {
        inner: right_raw,
        notified: false,
        notify: Arc::new(Notify::new()),
    };
    let (right_gate, hub_handle) = FrameGate::data(
        right_wrapped,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
    );
    let right_defer = mesh_transport::shared::DeferCloseStream::with_control(
        right_gate.skip_handshake_for_test(),
        hub_handle.defer_close(),
        true,
    );
    let right = WebSocketStream::from_raw_socket(right_defer, Role::Server, None).await;
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let bridge = tokio::spawn(pipe_bidirectional_gated(
        left,
        right,
        Vec::new(),
        quota,
        shutdown_rx,
        link_handle,
        hub_handle,
    ));

    let payload = Bytes::from(vec![0x7Du8; 512 * 1024]);
    let expected = payload.clone();
    let send_hub = tokio::spawn(async move {
        send_fragmented(&mut hub, payload, Data::Binary)
            .await
            .expect("hub send");
        hub
    });

    // 显式等待 Hub→Link 首片真正写出（处于反向分片直写中途）后再由 Link 半关闭。
    let (mut link_tx, mut link_rx) = link.split();
    timeout(Duration::from_secs(2), first_write.notified())
        .await
        .expect("等待 Hub→Link 写出首片超时");
    link_tx.close().await.expect("link half-close");

    let got = timeout(Duration::from_secs(5), link_rx.next())
        .await
        .expect("慢消费 Link 半关闭不应丢弃反向 512 KiB 在途帧")
        .expect("应收到完整大帧")
        .expect("ok");
    assert_eq!(got, Message::Binary(expected));
    let tail = timeout(Duration::from_secs(2), link_rx.next())
        .await
        .expect("尾随 Close 超时")
        .expect("尾随 Close")
        .expect("ok");
    assert!(matches!(tail, Message::Close(_)));

    let _hub = timeout(Duration::from_secs(2), send_hub)
        .await
        .expect("hub send timeout")
        .expect("join");
    let end = timeout(Duration::from_secs(2), bridge)
        .await
        .expect("bridge exit timeout")
        .expect("join");
    assert!(end.to_link >= (512 * 1024) as u64);
}

#[tokio::test]
async fn shutdown_drains_in_flight_fragmented_message_without_truncation() {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let src_seen = AtomicBool::new(false);
    let dst_seen = AtomicBool::new(false);
    let src_paused = AtomicBool::new(false);
    let dst_paused = AtomicBool::new(false);
    let writing = AtomicBool::new(false);
    let write_notify = Notify::new();
    let peer_writing = AtomicBool::new(false);
    let peer_write_notify = Notify::new();
    let forwarded = AtomicU64::new(0);
    let (_peer_tx, peer_rx) = watch::channel(false);
    let ctx = PumpContext {
        direction: "hub→link",
        src_seen: &src_seen,
        dst_seen: &dst_seen,
        src_read_paused: &src_paused,
        dst_read_paused: &dst_paused,
        writing: &writing,
        write_notify: &write_notify,
        peer_writing: &peer_writing,
        peer_write_notify: &peer_write_notify,
        forwarded_bytes: &forwarded,
        timing: BridgeTiming::default(),
        quota: InflightQuota::default(),
        gate_handle: None,
        dst_gate_handle: None,
        dst_defer_close: None,
        shutdown: Some(shutdown_rx),
        peer_closed: peer_rx,
    };

    // 发送 8 片 × 64 KiB = 512 KiB；第 2 片后显式触发 shutdown，必须完整写完全部 8 片才返回 relay_shutdown。
    let payload = vec![0x99u8; 8 * 64 * 1024];
    let expected_bytes = payload.len() as u64;
    let reader =
        stream::iter(vec![Ok::<_, WsError>(Message::binary(payload))]).chain(stream::pending());
    let (hit_tx, mut hit_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut written_frames = 0usize;
    let mut writer = Box::pin(sink::unfold(
        (&mut written_frames, hit_tx),
        |(count, tx), _msg: Message| async move {
            *count += 1;
            let _ = tx.send(*count);
            tokio::task::yield_now().await;
            Ok::<_, WsError>((count, tx))
        },
    ));

    let pump_task = async { pump(reader, &mut writer, ctx).await };
    let trigger = async {
        while let Some(c) = hit_rx.recv().await {
            if c == 2 {
                let _ = shutdown_tx.send(true);
                break;
            }
        }
    };
    let (reason, _) = timeout(Duration::from_secs(3), async {
        tokio::join!(pump_task, trigger)
    })
    .await
    .expect("优雅停机冲刷在途多片消息超时");
    drop(writer);
    assert_eq!(reason, "relay_shutdown");
    assert_eq!(
        written_frames, 8,
        "优雅停机不得在 FIN=0 分片中途强插 Close 截断消息"
    );
    assert_eq!(forwarded.load(Ordering::Relaxed), expected_bytes);
}

#[tokio::test]
async fn ping_tick_skips_send_when_peer_is_already_closing() {
    use mesh_transport::shared::DeferCloseControl;
    use tokio_tungstenite::tungstenite::error::ProtocolError;

    let src_seen = AtomicBool::new(false);
    let dst_seen = AtomicBool::new(false);
    let src_paused = AtomicBool::new(true);
    let dst_paused = AtomicBool::new(true);
    let writing = AtomicBool::new(false);
    let write_notify = Notify::new();
    let peer_writing = AtomicBool::new(false);
    let peer_write_notify = Notify::new();
    let forwarded = AtomicU64::new(0);
    let (_peer_tx, peer_rx) = watch::channel(false);
    let defer_close = DeferCloseControl::default();
    assert!(defer_close.try_begin_emit_close(std::task::Waker::noop()));
    assert!(defer_close.is_peer_closing());

    let ctx = PumpContext {
        direction: "link→hub",
        src_seen: &src_seen,
        dst_seen: &dst_seen,
        src_read_paused: &src_paused,
        dst_read_paused: &dst_paused,
        writing: &writing,
        write_notify: &write_notify,
        peer_writing: &peer_writing,
        peer_write_notify: &peer_write_notify,
        forwarded_bytes: &forwarded,
        timing: BridgeTiming {
            ping_interval: Duration::from_millis(10),
            max_missed_pongs: 1,
            paused_tick_tx: None,
        },
        quota: InflightQuota::default(),
        gate_handle: None,
        dst_gate_handle: None,
        dst_defer_close: Some(defer_close),
        shutdown: None,
        peer_closed: peer_rx,
    };

    let mut pings = 0usize;
    let mut writer = Box::pin(sink::unfold(&mut pings, |count, msg: Message| {
        if matches!(msg, Message::Ping(_)) {
            *count += 1;
        }
        std::future::ready(Err::<_, WsError>(WsError::Protocol(
            ProtocolError::SendAfterClosing,
        )))
    }));
    let mut missed = 0u8;
    assert_eq!(on_ping_tick(&mut writer, &ctx, &mut missed).await, None);
    assert_eq!(missed, 0);

    // 即使 missed_pongs 已达上限，对端已进入 peer_closing 也应等待正常收尾排空而非误报 ping 超时。
    missed = 1;
    assert_eq!(on_ping_tick(&mut writer, &ctx, &mut missed).await, None);
    drop(writer);
    assert_eq!(pings, 0);
    assert_eq!(missed, 1);
}
