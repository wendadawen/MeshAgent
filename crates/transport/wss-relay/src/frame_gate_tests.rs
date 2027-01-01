//! FrameGate 帧级配额门控与控制通道分片限流回归测试（V50-260 / V50-952）。

use std::io;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mesh_transport::shared::{CONTROL_WS_MESSAGE_BYTES, MAX_WS_FRAME_BYTES, MAX_WS_MESSAGE_BYTES};
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::*;
use crate::relay::{RelayConfig, serve};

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

#[tokio::test]
async fn zero_quota_blocks_data_frame_before_payload_while_passing_close() {
    let quota = InflightQuota::new(64 * 1024, 32 * 1024);
    let held = quota.try_acquire(64 * 1024).expect("占满全局配额");
    assert_eq!(quota.available_global(), 0);

    // 1. 数据帧在配额为 0 时必须在读取载荷前阻塞，零字节透传给上层组装。
    let (mut sender, receiver) = duplex(128 * 1024);
    let (mut gated, handle) = FrameGate::data(
        receiver,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
    )
    .skip_handshake_for_test_pair();
    let frame = masked_frame(true, 0x02, &vec![0xABu8; 32 * 1024]);
    sender.write_all(&frame).await.expect("写入 32 KiB 数据帧");

    let mut read_buf = vec![0u8; 64 * 1024];
    let pending = timeout(Duration::from_millis(80), gated.read(&mut read_buf)).await;
    assert!(
        pending.is_err(),
        "全局配额归零时不得将 32 KiB 数据帧放行给上层组装"
    );

    // 释放配额后，帧立即无损透传并归还到 handle 队列。
    drop(held);
    let n = timeout(Duration::from_secs(1), gated.read(&mut read_buf))
        .await
        .expect("释放配额后应立即恢复")
        .expect("读取成功");
    assert!(n > 0);
    let permit = handle.pop_completed().expect("应已生成已完成消息令牌");
    assert_eq!(permit.bytes_len(), 32 * 1024);
    drop(permit);
    assert_eq!(quota.available_global(), 64 * 1024);

    // 2. 控制帧（Close）在配额归零时必须绕过配额立即透传。
    let held2 = quota.try_acquire(64 * 1024).expect("再次占满全局配额");
    let (mut close_tx, close_rx) = duplex(1024);
    let (mut close_gate, _h2) = FrameGate::data(
        close_rx,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
    )
    .skip_handshake_for_test_pair();
    let close_frame = masked_frame(true, 0x08, &[]);
    close_tx.write_all(&close_frame).await.expect("写入 Close");
    let mut cbuf = [0u8; 16];
    let cn = timeout(Duration::from_secs(1), close_gate.read(&mut cbuf))
        .await
        .expect("配额归零时 Close 必须立即透传")
        .expect("read ok");
    assert_eq!(cn, close_frame.len());
    drop(held2);
    assert_eq!(quota.available_global(), 64 * 1024);
}

#[tokio::test]
async fn hub_control_rejects_empty_continuation_flood() {
    let (mut client, server) = duplex(64 * 1024);
    let gated = FrameGate::control(
        server,
        CONTROL_WS_MESSAGE_BYTES,
        MAX_CONTROL_MESSAGE_FRAGMENTS,
    )
    .skip_handshake_for_test();
    let mut ws = WebSocketStream::from_raw_socket(gated, Role::Server, None).await;

    // 连续写入超过上限的 FIN=0 空分片（首片 Text + 20 片 Continue）。
    client
        .write_all(&masked_frame(false, 0x01, &[]))
        .await
        .expect("first empty frag");
    for _ in 0..20 {
        client
            .write_all(&masked_frame(false, 0x00, &[]))
            .await
            .expect("empty continue frag");
    }
    let err = timeout(Duration::from_secs(1), ws.next())
        .await
        .expect("应立即拦截空分片洪水")
        .expect("应返回错误")
        .expect_err("必须以协议/数据错误断开");
    assert!(
        err.to_string().contains("分片数超出安全上限")
            || matches!(err, tokio_tungstenite::tungstenite::Error::Io(_)),
        "意外错误: {err}"
    );
}

#[tokio::test]
async fn hub_control_endpoint_end_to_end_disconnects_empty_continuation_flood() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(serve(listener, RelayConfig::default()));

    let mut tcp = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let req = format!(
        "GET /hub?node_id=frag-flood HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    tcp.write_all(req.as_bytes()).await.expect("write upgrade");
    let mut resp = [0u8; 512];
    let n = timeout(Duration::from_secs(2), tcp.read(&mut resp))
        .await
        .expect("101 timeout")
        .expect("read ok");
    assert!(
        std::str::from_utf8(&resp[..n])
            .unwrap_or("")
            .contains("101")
    );

    // 发送首片 + 32 片 0 字节 Continuation（远低于 16 KiB），服务端必须主动断开连接。
    let mut flood = masked_frame(false, 0x01, &[]);
    for _ in 0..32 {
        flood.extend_from_slice(&masked_frame(false, 0x00, &[]));
    }
    let _ = tcp.write_all(&flood).await;

    let mut sink = [0u8; 64];
    let closed = timeout(Duration::from_secs(2), async {
        loop {
            match tcp.read(&mut sink).await {
                Ok(0) => return true,
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => return true,
                Err(_) => return true,
            }
        }
    })
    .await
    .expect("控制通道遇空分片洪水必须在 2s 内断开");
    assert!(closed);
    server.abort();
}

#[tokio::test]
async fn large_reserve_prevents_small_pool_from_starving_large_message_holder() {
    let quota = InflightQuota::default();
    let max_msg = MAX_WS_MESSAGE_BYTES;
    let small_cap = quota.available_global() - max_msg; // 28 MiB

    // 占满整个 28 MiB 小消息池
    let mut small_permits = Vec::new();
    for _ in 0..28 {
        let (p, promoted) = quota
            .try_acquire_frame(1024 * 1024, 0, 0, 0, false)
            .expect("小消息池未满时应允许申请");
        assert_eq!(promoted, Promotion::None);
        small_permits.push(p);
    }
    assert_eq!(quota.available_global(), max_msg);
    assert!(
        quota.try_acquire_frame(64 * 1024, 0, 0, 0, false).is_none(),
        "小消息池已满时不得侵占 36 MiB 大消息预留区"
    );

    // 此时独占巨型槽仍可完整申请 36 MiB，彻底消除死锁可能。
    let (mut large, promoted) = quota
        .try_acquire_frame(64 * 1024, 1024 * 1024, 0, 0, false)
        .expect("大消息预留区应保证首片晋升");
    assert_eq!(promoted, Promotion::ToJumbo);
    for _ in 0..((max_msg / (64 * 1024)) - 1) {
        let (p, prom) = quota
            .try_acquire_frame(64 * 1024, large.bytes_len(), 0, 0, true)
            .expect("已持有巨型槽位时后续分片必须始终成功");
        assert_eq!(prom, Promotion::None);
        large.merge(p);
    }
    assert!(
        quota
            .try_acquire_frame(64 * 1024, 1024 * 1024, 0, 0, false)
            .is_none(),
        "同时不得允许第二条巨型消息进入"
    );
    drop(large);
    drop(small_permits);
    assert_eq!(quota.available_global(), small_cap + max_msg);
}

#[tokio::test]
async fn frame_gate_tracks_waiting_quota_and_defers_close_during_active_send() {
    let quota = InflightQuota::new(64 * 1024, 32 * 1024);
    let held = quota.try_acquire(64 * 1024).expect("占满全局配额");

    let (mut tx, rx) = duplex(128 * 1024);
    let (mut gated, handle) =
        FrameGate::data(rx, quota.clone(), MAX_WS_FRAME_BYTES, MAX_WS_MESSAGE_BYTES)
            .skip_handshake_for_test_pair();
    let data_frame = masked_frame(true, 0x02, &vec![0xAAu8; 32 * 1024]);
    tx.write_all(&data_frame).await.expect("write data");
    let mut buf = vec![0u8; 64 * 1024];
    assert!(
        timeout(Duration::from_millis(50), gated.read(&mut buf))
            .await
            .is_err()
    );
    assert!(
        handle.is_waiting_quota(),
        "等待配额时必须置位 waiting_quota 以避免探活误杀"
    );
    drop(held);
    let mut drained = 0usize;
    timeout(Duration::from_secs(1), async {
        while drained < data_frame.len() {
            let n = gated.read(&mut buf).await.expect("read ok");
            assert!(n > 0);
            drained += n;
        }
    })
    .await
    .expect("恢复并读完数据帧超时");
    assert_eq!(drained, data_frame.len());
    assert!(
        !handle.is_waiting_quota(),
        "取得配额后必须清除 waiting_quota"
    );
    drop(handle.pop_completed());

    // 活跃发送守卫持有期间，FrameGate::data 内建被动 Close 延迟递交：半截 Close 不置位 peer_closing，
    // 完整 Close 暂存而不阻塞数据帧，释放守卫后立刻递交。
    let send_guard = handle.defer_close().try_enter_send().expect("enter send");
    let close_wire = masked_frame(true, 0x08, &[0x03, 0xE8]);
    tx.write_all(&close_wire[..2])
        .await
        .expect("write partial close hdr");
    let mut cbuf = [0u8; 32];
    assert!(
        timeout(Duration::from_millis(50), gated.read(&mut cbuf))
            .await
            .is_err(),
        "半截 Close 不应递交"
    );
    assert!(
        !handle.defer_close().is_peer_closing(),
        "半截 Close 不得提前置位 peer_closing"
    );
    tx.write_all(&close_wire[2..])
        .await
        .expect("write rest of close");
    assert!(
        timeout(Duration::from_millis(50), gated.read(&mut cbuf))
            .await
            .is_err(),
        "活跃多片发送期间不得提前递交被动 Close"
    );
    assert!(handle.defer_close().is_peer_closing());
    assert!(
        handle.defer_close().try_enter_send().is_none(),
        "已收到被动 Close 后不得启动新发送"
    );
    drop(send_guard);
    let cn = timeout(Duration::from_secs(1), gated.read(&mut cbuf))
        .await
        .expect("发送结束后必须立即递交暂存 Close")
        .expect("read close");
    assert_eq!(&cbuf[..cn], close_wire.as_slice());
}

#[tokio::test]
async fn frame_gate_batches_multiple_ready_frames_in_single_read() {
    let quota = InflightQuota::default();
    let (mut tx, rx) = duplex(16 * 1024);
    let (mut gated, handle) =
        FrameGate::data(rx, quota.clone(), MAX_WS_FRAME_BYTES, MAX_WS_MESSAGE_BYTES)
            .skip_handshake_for_test_pair();
    let f1 = masked_frame(true, 0x02, b"alpha");
    let f2 = masked_frame(true, 0x01, b"beta-payload");
    let f3 = masked_frame(true, 0x09, b"p"); // Ping
    let expected = [f1.as_slice(), f2.as_slice(), f3.as_slice()].concat();
    tx.write_all(&expected).await.expect("write batch");

    let mut out = vec![0u8; 256];
    let n = timeout(Duration::from_secs(1), gated.read(&mut out))
        .await
        .expect("batched read timeout")
        .expect("read ok");
    assert_eq!(&out[..n], expected.as_slice());
    let p1 = handle.pop_completed().expect("f1 permit");
    let p2 = handle.pop_completed().expect("f2 permit");
    assert_eq!(p1.bytes_len(), 5);
    assert_eq!(p2.bytes_len(), 12);
    drop(p1);
    drop(p2);
    assert_eq!(quota.debug_state(), (quota.available_global(), 0, 0, false));
}

#[tokio::test]
async fn data_gate_with_real_ws_client_releases_all_permits_on_drop() {
    let quota = InflightQuota::default();
    let initial = quota.available_global();
    let (client_io, server_io) = duplex(128 * 1024);
    let (gated, handle) = FrameGate::data(
        server_io,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
    )
    .skip_handshake_for_test_pair();
    let mut server_ws = WebSocketStream::from_raw_socket(gated, Role::Server, None).await;
    let mut client_ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
    let msg = vec![0x33u8; 4096];
    client_ws
        .send(Message::binary(msg.clone()))
        .await
        .expect("send");
    let got = timeout(Duration::from_secs(1), server_ws.next())
        .await
        .expect("recv")
        .expect("some")
        .expect("ok");
    assert_eq!(got, Message::binary(msg));
    assert_eq!(quota.available_global(), initial - 4096);
    drop(server_ws);
    drop(handle);
    assert_eq!(quota.available_global(), initial, "析构后必须归还全部配额");
}

#[tokio::test]
async fn small_to_medium_to_jumbo_promotion_releases_zero_leak_in_frame_gate() {
    const KIB: usize = 1024;
    const CHUNK: usize = 64 * KIB;
    let quota = InflightQuota::default();
    let initial = quota.available_global();
    assert_eq!(quota.debug_state(), (initial, 0, 0, false));

    let (mut tx, rx) = duplex(128 * KIB);
    let (mut gated, handle) =
        FrameGate::data(rx, quota.clone(), MAX_WS_FRAME_BYTES, MAX_WS_MESSAGE_BYTES)
            .skip_handshake_for_test_pair();
    let mut buf = vec![0u8; 128 * KIB];
    let payload = vec![0x42u8; CHUNK];
    // 发送 16 片 64 KiB（共 1 MiB，仍处小池）。
    for idx in 0..16 {
        let frame = masked_frame(false, if idx == 0 { 0x02 } else { 0x00 }, &payload);
        let mut got = 0usize;
        tokio::join!(
            async { tx.write_all(&frame).await.expect("write") },
            async {
                while got < frame.len() {
                    let n = gated.read(&mut buf).await.expect("read");
                    assert!(n > 0);
                    got += n;
                }
            }
        );
    }
    assert_eq!(
        quota.debug_state(),
        (initial - 16 * CHUNK, 16 * CHUNK, 0, false)
    );

    // 第 17 片触发 ToMedium：small_used 必须清零，medium_used 必须精确为 1088 KiB。
    let f17 = masked_frame(false, 0x00, &payload);
    let mut got = 0usize;
    tokio::join!(async { tx.write_all(&f17).await.expect("w17") }, async {
        while got < f17.len() {
            got += gated.read(&mut buf).await.expect("r17");
        }
    });
    assert_eq!(
        quota.debug_state(),
        (initial - 17 * CHUNK, 0, 17 * CHUNK, false)
    );

    // 续发至 129 片（8 MiB + 64 KiB），第 129 片触发 ToJumbo：medium_used 必须归零且无任何泄漏。
    for idx in 17..129 {
        let frame = masked_frame(idx == 128, 0x00, &payload);
        let mut n_got = 0usize;
        tokio::join!(async { tx.write_all(&frame).await.expect("w") }, async {
            while n_got < frame.len() {
                n_got += gated.read(&mut buf).await.expect("r");
            }
        });
    }
    assert_eq!(quota.debug_state(), (initial - 129 * CHUNK, 0, 0, true));

    let finished = handle.pop_completed().expect("completed jumbo permit");
    drop(finished);
    assert_eq!(
        quota.debug_state(),
        (initial, 0, 0, false),
        "ToMedium -> ToJumbo -> Drop 后不得泄漏任何 small/medium/jumbo 配额"
    );
}

#[tokio::test]
async fn data_gate_rejects_empty_continuation_flood_and_excess_fragments() {
    let quota = InflightQuota::default();

    // 1. 连续 0 字节 FIN=0 Continuation 洪水必须被拒绝。
    let (mut tx1, rx1) = duplex(64 * 1024);
    let (mut g1, _h1) =
        FrameGate::data(rx1, quota.clone(), MAX_WS_FRAME_BYTES, MAX_WS_MESSAGE_BYTES)
            .skip_handshake_for_test_pair();
    let mut flood = masked_frame(false, 0x02, &[]);
    for _ in 0..(MAX_CONSECUTIVE_EMPTY_FRAGMENTS + 2) {
        flood.extend_from_slice(&masked_frame(false, 0x00, &[]));
    }
    tx1.write_all(&flood).await.expect("write empty flood");
    let mut buf = [0u8; 4096];
    let err1 = timeout(Duration::from_secs(1), async {
        loop {
            match g1.read(&mut buf).await {
                Ok(0) => panic!("应报 InvalidData 而非 EOF"),
                Ok(_) => continue,
                Err(e) => break e,
            }
        }
    })
    .await
    .expect("应立即拦截空分片洪水");
    assert_eq!(err1.kind(), io::ErrorKind::InvalidData);
    assert!(err1.to_string().contains("空分片"));

    // 2. 非空 1 字节分片超过 MAX_DATA_MESSAGE_FRAGMENTS 同样必须被拒绝。
    let (mut tx2, rx2) = duplex(128 * 1024);
    let (mut g2, _h2) =
        FrameGate::data(rx2, quota.clone(), MAX_WS_FRAME_BYTES, MAX_WS_MESSAGE_BYTES)
            .skip_handshake_for_test_pair();
    let writer = tokio::spawn(async move {
        let _ = tx2.write_all(&masked_frame(false, 0x02, &[1])).await;
        for _ in 0..(MAX_DATA_MESSAGE_FRAGMENTS + 4) {
            if tx2
                .write_all(&masked_frame(false, 0x00, &[1]))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let err2 = timeout(Duration::from_secs(3), async {
        loop {
            match g2.read(&mut buf).await {
                Ok(0) => panic!("应报 InvalidData 而非 EOF"),
                Ok(_) => continue,
                Err(e) => break e,
            }
        }
    })
    .await
    .expect("应立即拦截超限分片数");
    assert_eq!(err2.kind(), io::ErrorKind::InvalidData);
    assert!(err2.to_string().contains("分片数超出安全上限"));
    drop(g2);
    drop(_h2);
    let _ = writer.await;
    assert_eq!(quota.debug_state(), (quota.available_global(), 0, 0, false));
}

trait SkipPairExt<S> {
    fn skip_handshake_for_test_pair(self) -> (FrameGate<S>, FrameQuotaHandle);
}

impl<S> SkipPairExt<S> for (FrameGate<S>, FrameQuotaHandle) {
    fn skip_handshake_for_test_pair(self) -> (FrameGate<S>, FrameQuotaHandle) {
        (self.0.skip_handshake_for_test(), self.1)
    }
}
