//! 中继尾帧优雅冲刷、全局配额耗尽下 Close/EOF 透传与双向 PauseGuard 死链回收测试。

use std::sync::Arc;

use futures_util::{StreamExt, sink, stream};
use tokio::io::{DuplexStream, duplex};
use tokio::sync::Notify;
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

#[tokio::test]
async fn graceful_close_drains_tail_frame_beyond_2s_without_silent_drop() {
    let src_seen = AtomicBool::new(false);
    let dst_seen = AtomicBool::new(false);
    let src_paused = AtomicBool::new(false);
    let dst_paused = AtomicBool::new(false);
    let forwarded = AtomicU64::new(0);
    let ctx = PumpContext {
        direction: "link→hub",
        src_seen: &src_seen,
        dst_seen: &dst_seen,
        src_read_paused: &src_paused,
        dst_read_paused: &dst_paused,
        forwarded_bytes: &forwarded,
        timing: BridgeTiming::default(),
        quota: InflightQuota::default(),
        gate_handle: None,
    };

    // 发送 384 KiB（6 片 × 64 KiB）后立即收到优雅 Close；每片写窗口周期 400ms，总耗时约 2.4s (> 2s)。
    let payload = vec![0x5Eu8; 6 * 64 * 1024];
    let expected_bytes = payload.len() as u64;
    let reader = stream::iter(vec![
        Ok::<_, WsError>(Message::binary(payload)),
        Ok(Message::Close(None)),
    ]);
    let mut tick = interval(Duration::from_millis(400));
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
        "测试应真实跨越旧的 2s 截断窗口，实际耗时: {:?}",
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
    let forwarded = AtomicU64::new(0);
    let ctx = PumpContext {
        direction: "link→hub",
        src_seen: &src_seen,
        dst_seen: &dst_seen,
        src_read_paused: &src_paused,
        dst_read_paused: &dst_paused,
        forwarded_bytes: &forwarded,
        timing: BridgeTiming::default(),
        quota: InflightQuota::default(),
        gate_handle: None,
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
            Err::<(), _>(WsError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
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
    let forwarded = AtomicU64::new(0);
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
        forwarded_bytes: &forwarded,
        timing,
        quota: InflightQuota::default(),
        gate_handle: None,
    };

    let mut pings = 0usize;
    let mut writer = Box::pin(sink::unfold(&mut pings, |count, msg: Message| {
        if matches!(msg, Message::Ping(_)) {
            *count += 1;
        }
        std::future::ready(Ok::<_, WsError>(count))
    }));
    let mut missed = 0u8;
    // 双向均暂停时，不得继续压制 Ping；首轮发送 Ping，次轮即判定超时回收。
    assert_eq!(on_ping_tick(&mut writer, &ctx, &mut missed).await, None);
    assert_eq!(missed, 1);
    assert_eq!(
        on_ping_tick(&mut writer, &ctx, &mut missed).await,
        Some("link_ping_timeout")
    );
    assert_eq!(pings, 1);
}

#[tokio::test]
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

    // Link 发送一条 1 KiB 消息使 pump 进入 acquire_quota_with_ping，随后立刻优雅关闭。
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
