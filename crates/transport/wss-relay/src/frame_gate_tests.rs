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
            .try_acquire_frame(1024 * 1024, 0, 0, false)
            .expect("小消息池未满时应允许申请");
        assert!(!promoted);
        small_permits.push(p);
    }
    assert_eq!(quota.available_global(), max_msg);
    assert!(
        quota.try_acquire_frame(64 * 1024, 0, 0, false).is_none(),
        "小消息池已满时不得侵占 36 MiB 大消息预留区"
    );

    // 此时独占大消息槽仍可完整申请 36 MiB，彻底消除死锁可能。
    let (mut large, promoted) = quota
        .try_acquire_frame(64 * 1024, 1024 * 1024, 0, false)
        .expect("大消息预留区应保证首片晋升");
    assert!(promoted);
    for _ in 0..((max_msg / (64 * 1024)) - 1) {
        let (p, prom) = quota
            .try_acquire_frame(64 * 1024, large.bytes_len(), 0, true)
            .expect("已持有大消息槽位时后续分片必须始终成功");
        assert!(!prom);
        large.merge(p);
    }
    assert!(
        quota
            .try_acquire_frame(64 * 1024, 1024 * 1024, 0, false)
            .is_none(),
        "同时不得允许第二条大消息进入"
    );
    drop(large);
    drop(small_permits);
    assert_eq!(quota.available_global(), small_cap + max_msg);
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

trait SkipPairExt<S> {
    fn skip_handshake_for_test_pair(self) -> (FrameGate<S>, FrameQuotaHandle);
}

impl<S> SkipPairExt<S> for (FrameGate<S>, FrameQuotaHandle) {
    fn skip_handshake_for_test_pair(self) -> (FrameGate<S>, FrameQuotaHandle) {
        (self.0.skip_handshake_for_test(), self.1)
    }
}
