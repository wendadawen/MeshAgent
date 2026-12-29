//! `FrameGate` 分片消息（`FIN=0`）重组进展超时与总时长上限回归测试。

use std::io;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mesh_transport::shared::{DeferCloseStream, MAX_WS_FRAME_BYTES, MAX_WS_MESSAGE_BYTES};
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::FragmentTimeouts;
use crate::frame_gate::FrameGate;
use crate::pipe::{BridgeTiming, InflightQuota, pipe_bidirectional_gated_with_timing};

fn masked_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(14 + payload.len());
    out.push((if fin { 0x80 } else { 0x00 }) | (opcode & 0x0F));
    if payload.len() <= 125 {
        out.push(0x80 | (payload.len() as u8));
    } else if payload.len() <= u16::MAX as usize {
        out.push(0x80 | 126);
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    out.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ mask[i % 4]);
    }
    out
}

async fn drain_frame<R: AsyncReadExt + Unpin>(reader: &mut R, len: usize, buf: &mut [u8]) {
    let mut got = 0usize;
    while got < len {
        let n = reader.read(buf).await.expect("read frame");
        assert!(n > 0, "unexpected EOF while draining frame");
        got += n;
    }
}

#[tokio::test]
async fn fragment_timeout_disconnects_stalled_jumbo_holder_despite_pong_replies() {
    let quota = InflightQuota::default();
    let initial = quota.available_global();
    let timeouts = FragmentTimeouts {
        progress: Duration::from_millis(120),
        total: Duration::from_millis(600),
    };

    let (mut link_raw, left_raw) = duplex(128 * 1024);
    let (hub_io, right_raw) = duplex(64 * 1024);
    let (left_gate, link_handle) = FrameGate::data_with_timeouts(
        left_raw,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
        timeouts,
    );
    let left_defer = DeferCloseStream::with_control(
        left_gate.skip_handshake_for_test(),
        link_handle.defer_close(),
        true,
    );
    let left = WebSocketStream::from_raw_socket(left_defer, Role::Server, None).await;
    let (right_gate, hub_handle) = FrameGate::data_with_timeouts(
        right_raw,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
        timeouts,
    );
    let right_defer = DeferCloseStream::with_control(
        right_gate.skip_handshake_for_test(),
        hub_handle.defer_close(),
        true,
    );
    let right = WebSocketStream::from_raw_socket(right_defer, Role::Server, None).await;
    let mut hub = WebSocketStream::from_raw_socket(hub_io, Role::Client, None).await;

    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    // 刻意拉大 max_missed_pongs，确保即使 Link 持续回 Pong 且未触发 Ping 超时，也必须被分片重组超时切断。
    let timing = BridgeTiming {
        ping_interval: Duration::from_millis(20),
        max_missed_pongs: 50,
        paused_tick_tx: None,
    };
    let bridge = tokio::spawn(pipe_bidirectional_gated_with_timing(
        left,
        right,
        timing,
        quota.clone(),
        shutdown_rx,
        link_handle,
        hub_handle,
    ));

    // 写入 129 片 × 64 KiB（共 8 MiB + 64 KiB，全部 FIN=0）晋升并独占全局唯一 jumbo_holder。
    let chunk = vec![0x5Au8; 64 * 1024];
    for idx in 0..129 {
        let frame = masked_frame(false, if idx == 0 { 0x02 } else { 0x00 }, &chunk);
        link_raw.write_all(&frame).await.expect("write FIN=0 chunk");
    }
    timeout(Duration::from_secs(2), async {
        while !quota.debug_state().3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("等待占住 jumbo_holder 超时");

    // 模拟攻击者：不再发送后续数据分片，仅持续响应 Ping/发送 Pong。
    let hub_drain = tokio::spawn(async move {
        while let Some(Ok(msg)) = hub.next().await {
            if let Message::Ping(d) = msg {
                let _ = hub.send(Message::Pong(d)).await;
            }
        }
    });
    let pong_spam = tokio::spawn(async move {
        let mut tick = interval(Duration::from_millis(15));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let pong = masked_frame(true, 0x0A, &[0x42; 64]);
        while link_raw.write_all(&pong).await.is_ok() {
            tick.tick().await;
        }
    });

    let end = timeout(Duration::from_secs(2), bridge)
        .await
        .expect("占住 jumbo_holder 仅回 Pong 的连接必须在超时内断开")
        .expect("join bridge");
    assert_eq!(end.reason, "link_read_error");
    assert_eq!(
        quota.debug_state(),
        (initial, 0, 0, false),
        "超时断开后必须立即完整归还配额与 jumbo_holder"
    );
    pong_spam.abort();
    hub_drain.abort();
}

#[tokio::test]
async fn control_pong_with_payload_and_empty_continuation_do_not_renew_progress() {
    let quota = InflightQuota::default();
    let initial = quota.available_global();
    let timeouts = FragmentTimeouts {
        progress: Duration::from_millis(100),
        total: Duration::from_millis(800),
    };
    let (mut tx, rx) = duplex(128 * 1024);
    let (gate, handle) = FrameGate::data_with_timeouts(
        rx,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
        timeouts,
    );
    let mut gated = gate.skip_handshake_for_test();
    let first = masked_frame(false, 0x02, &vec![0x11u8; 64 * 1024]);
    let mut buf = vec![0u8; 128 * 1024];
    tokio::join!(
        async { tx.write_all(&first).await.expect("write first") },
        drain_frame(&mut gated, first.len(), &mut buf)
    );
    assert_eq!(quota.debug_state().1, 64 * 1024);

    let spam = tokio::spawn(async move {
        let mut tick = interval(Duration::from_millis(25));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let pong = masked_frame(true, 0x0A, &[0x99; 125]);
        let empty = masked_frame(false, 0x00, &[]);
        for idx in 0..20 {
            tick.tick().await;
            let frame = if idx < 4 { &empty } else { &pong };
            if tx.write_all(frame).await.is_err() {
                break;
            }
        }
    });

    let started = Instant::now();
    let err = timeout(Duration::from_secs(1), async {
        loop {
            match gated.read(&mut buf).await {
                Ok(0) => panic!("应报 TimedOut 而非 EOF"),
                Ok(_) => continue,
                Err(e) => break e,
            }
        }
    })
    .await
    .expect("Pong 载荷与空 Continuation 不得续期进展超时");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert!(err.to_string().contains("无进展超时"), "实际: {err}");
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "应在进展超时内断开而非拖到总时长上限: {:?}",
        started.elapsed()
    );
    assert_eq!(quota.debug_state(), (initial, 0, 0, false));
    drop(handle);
    spam.abort();
}

#[tokio::test]
async fn fragment_payload_bytes_renew_progress_but_total_cap_stops_trickle() {
    let quota = InflightQuota::default();
    let initial = quota.available_global();
    let timeouts = FragmentTimeouts {
        progress: Duration::from_millis(90),
        total: Duration::from_millis(230),
    };
    let (mut tx, rx) = duplex(64 * 1024);
    let (gate, handle) = FrameGate::data_with_timeouts(
        rx,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
        timeouts,
    );
    let mut gated = gate.skip_handshake_for_test();
    let trickle = tokio::spawn(async move {
        let mut tick = interval(Duration::from_millis(45));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let first = masked_frame(false, 0x02, &[0x22u8; 16]);
        tx.write_all(&first).await.expect("write first");
        let cont = masked_frame(false, 0x00, &[0x33u8; 1]);
        loop {
            tick.tick().await;
            if tx.write_all(&cont).await.is_err() {
                break;
            }
        }
    });

    let started = Instant::now();
    let mut buf = [0u8; 4096];
    let err = timeout(Duration::from_secs(1), async {
        loop {
            match gated.read(&mut buf).await {
                Ok(0) => panic!("应报 TimedOut 而非 EOF"),
                Ok(_) => continue,
                Err(e) => break e,
            }
        }
    })
    .await
    .expect("持续慢滴分片必须触发总时长上限");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert!(err.to_string().contains("总时长超时"), "实际: {err}");
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "真实载荷字节应续期进展超时直到触达总时长上限: {:?}",
        started.elapsed()
    );
    assert_eq!(quota.debug_state(), (initial, 0, 0, false));
    drop(handle);
    trickle.abort();
}

#[tokio::test]
async fn empty_fin0_and_stalled_final_fin1_payload_timeout_and_release_quota() {
    let quota = InflightQuota::default();
    let initial = quota.available_global();
    let timeouts = FragmentTimeouts {
        progress: Duration::from_millis(70),
        total: Duration::from_millis(400),
    };

    // 1. 0 字节 FIN=0 首片后静默也必须超时。
    let (mut tx1, rx1) = duplex(1024);
    let (g1, _h1) = FrameGate::data_with_timeouts(
        rx1,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
        timeouts,
    );
    let mut g1 = g1.skip_handshake_for_test();
    let empty_first = masked_frame(false, 0x02, &[]);
    let mut buf = vec![0u8; 128 * 1024];
    tokio::join!(
        async { tx1.write_all(&empty_first).await.expect("write empty fin0") },
        drain_frame(&mut g1, empty_first.len(), &mut buf)
    );
    let err1 = timeout(Duration::from_secs(1), g1.read(&mut buf))
        .await
        .expect("0 字节 FIN=0 静默超时")
        .expect_err("应报 TimedOut");
    assert_eq!(err1.kind(), io::ErrorKind::TimedOut);

    // 2. FIN=0 后发送 FIN=1 帧头并扣留载荷时，已移入 completed 的令牌也必须在超时时立刻释放。
    let (mut tx2, rx2) = duplex(128 * 1024);
    let (g2, h2) = FrameGate::data_with_timeouts(
        rx2,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
        timeouts,
    );
    let mut g2 = g2.skip_handshake_for_test();
    let f1 = masked_frame(false, 0x02, &vec![0x77u8; 64 * 1024]);
    tokio::join!(
        async { tx2.write_all(&f1).await.expect("write f1") },
        drain_frame(&mut g2, f1.len(), &mut buf)
    );
    let full_fin = masked_frame(true, 0x00, &vec![0x88u8; 64 * 1024]);
    tx2.write_all(&full_fin[..9])
        .await
        .expect("write partial fin1");
    let err2 = timeout(Duration::from_secs(1), async {
        loop {
            match g2.read(&mut buf).await {
                Ok(0) => panic!("应报 TimedOut 而非 EOF"),
                Ok(_) => continue,
                Err(e) => break e,
            }
        }
    })
    .await
    .expect("FIN=1 载荷卡死必须超时");
    assert_eq!(err2.kind(), io::ErrorKind::TimedOut);
    assert_eq!(quota.debug_state(), (initial, 0, 0, false));
    assert!(h2.pop_completed().is_none());
}

#[tokio::test]
async fn quota_wait_exempts_progress_timeout_until_total_cap() {
    let quota = InflightQuota::new(128 * 1024, 64 * 1024);
    let held = quota.try_acquire(64 * 1024).expect("hold half quota");
    let timeouts = FragmentTimeouts {
        progress: Duration::from_millis(60),
        total: Duration::from_millis(240),
    };
    let (mut tx, rx) = duplex(128 * 1024);
    let (gate, _h) = FrameGate::data_with_timeouts(
        rx,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
        timeouts,
    );
    let mut gated = gate.skip_handshake_for_test();
    let f1 = masked_frame(false, 0x02, &vec![0xAAu8; 64 * 1024]);
    let mut buf = vec![0u8; 128 * 1024];
    tokio::join!(
        async { tx.write_all(&f1).await.expect("write f1") },
        drain_frame(&mut gated, f1.len(), &mut buf)
    );
    let f2 = masked_frame(false, 0x00, &vec![0xBBu8; 64 * 1024]);
    tx.write_all(&f2).await.expect("write f2");

    // 超过 progress (60ms) 但在 total (240ms) 内，因等待中继配额不得被无进展超时误杀。
    assert!(
        timeout(Duration::from_millis(120), gated.read(&mut buf))
            .await
            .is_err()
    );
    // 到达 total (240ms) 后必须立即超时并归还 f1 的 64 KiB。
    let err = timeout(Duration::from_secs(1), gated.read(&mut buf))
        .await
        .expect("等待配额超出 total 上限必须超时")
        .expect_err("应报 TimedOut");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert!(err.to_string().contains("总时长超时"), "实际: {err}");
    assert_eq!(quota.available_global(), 64 * 1024);
    drop(held);
    assert_eq!(quota.available_global(), 128 * 1024);
}
