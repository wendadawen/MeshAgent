//! 无囤积在途字节配额池回归测试：验证大帧等待不触发全中继小帧 HoL 阻塞且取消零泄漏。

use futures_util::{SinkExt, StreamExt};
use mesh_transport::shared::send_fragmented;
use tokio::io::{DuplexStream, duplex};
use tokio::time::{Duration, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::protocol::frame::coding::Data;
use tokio_tungstenite::tungstenite::{Bytes, Message};

use super::*;
use crate::pipe::{BridgeTiming, pipe_bidirectional_with_quota};

async fn ws_pair(buf: usize) -> (WebSocketStream<DuplexStream>, WebSocketStream<DuplexStream>) {
    let (client, relay) = duplex(buf);
    (
        WebSocketStream::from_raw_socket(client, Role::Client, None).await,
        WebSocketStream::from_raw_socket(relay, Role::Server, None).await,
    )
}

#[tokio::test]
async fn large_waiter_does_not_hoard_remaining_quota_or_hol_block_small_bridges() {
    // 选用超过 64 KiB 分片阈值的缩尺配额（256 KiB / 128 KiB / 129 KiB），在完整验证多片重组与无囤积配额的同时避免 Debug 低核 CI 下 33 MiB 掩码耗时触发探活超时。
    const KIB: usize = 1024;
    let quota = InflightQuota::new(256 * KIB, 16 * KIB);

    // 1. 桥 1 占住 128 KiB 全局在途配额（Hub 1 暂不消费）
    let (mut link1, left1) = ws_pair(64 * KIB).await;
    let (_hub1_stalled, right1) = ws_pair(4096).await;
    let bridge1 = tokio::spawn(pipe_bidirectional_with_quota(
        left1,
        right1,
        Vec::new(),
        BridgeTiming::default(),
        quota.clone(),
    ));
    let send1 = tokio::spawn(async move {
        let _ = send_fragmented(
            &mut link1,
            Bytes::from(vec![0x11u8; 128 * KIB]),
            Data::Binary,
        )
        .await;
        link1
    });
    timeout(Duration::from_secs(5), async {
        while quota.available_global() > 128 * KIB {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("等待桥 1 占用 128 KiB 超时");
    assert_eq!(quota.available_global(), 128 * KIB);

    // 2. 桥 2 申请 129 KiB（大于剩余 128 KiB）：必须挂起等待且绝不囤积剩余 128 KiB
    let (mut link2, left2) = ws_pair(64 * KIB).await;
    let (mut hub2, right2) = ws_pair(64 * KIB).await;
    let (paused_tx, mut paused_rx) = tokio::sync::mpsc::unbounded_channel();
    let timing2 = BridgeTiming {
        ping_interval: Duration::from_millis(50),
        max_missed_pongs: 4,
        paused_tick_tx: Some(paused_tx),
    };
    let bridge2 = tokio::spawn(pipe_bidirectional_with_quota(
        left2,
        right2,
        Vec::new(),
        timing2,
        quota.clone(),
    ));
    let send2 = tokio::spawn(async move {
        send_fragmented(
            &mut link2,
            Bytes::from(vec![0x22u8; 129 * KIB]),
            Data::Binary,
        )
        .await
        .expect("桥 2 发送 129 KiB");
        link2
    });
    // Hub 2 保持活跃响应探活 Ping，避免等待配额期间误触发 hub_ping_timeout，并在收帧后保持连接至优雅关闭。
    let recv2 = tokio::spawn(async move {
        loop {
            match hub2.next().await {
                Some(Ok(Message::Ping(d))) => hub2.send(Message::Pong(d)).await.expect("回 Pong"),
                Some(Ok(Message::Binary(d))) => break (d, hub2),
                other => panic!("桥 2 唤醒后期望收到 129 KiB，实际: {other:?}"),
            }
        }
    });
    timeout(Duration::from_secs(5), paused_rx.recv())
        .await
        .expect("等待桥 2 进入全局配额等待超时")
        .expect("桥 2 应已进入 PauseGuard 等待 129 KiB");
    assert_eq!(
        quota.available_global(),
        128 * KIB,
        "桥 2 等待 129 KiB 时绝不得囤积剩余 128 KiB 配额"
    );

    // 3. 桥 3 在桥 2 排队期间发送 64B 小消息：必须立即无阻塞直通，杜绝全中继 HoL 冻结
    let (mut link3, left3) = ws_pair(4096).await;
    let (mut hub3, right3) = ws_pair(4096).await;
    let bridge3 = tokio::spawn(pipe_bidirectional_with_quota(
        left3,
        right3,
        Vec::new(),
        BridgeTiming::default(),
        quota.clone(),
    ));
    let tiny = vec![0x33u8; 64];
    timeout(Duration::from_secs(1), async {
        link3
            .send(Message::binary(tiny.clone()))
            .await
            .expect("桥 3 发送 64B");
        assert_eq!(
            hub3.next().await.transpose().expect("桥 3 接收"),
            Some(Message::binary(tiny))
        );
        link3.close(None).await.expect("关闭桥 3");
        bridge3.await.expect("桥 3 退出");
    })
    .await
    .expect("桥 3 发送 64B 小消息被桥 2 HoL 阻塞");

    // 4. 取消桥 1 立即归还 128 KiB -> 桥 2 立刻唤醒并完整交付 129 KiB -> 结束后 100% 归还零泄漏
    bridge1.abort();
    let _ = bridge1.await;
    send1.abort();

    let (got2, _hub2) = timeout(Duration::from_secs(5), recv2)
        .await
        .expect("桥 1 释放后桥 2 未及时唤醒")
        .expect("recv2 任务");
    assert_eq!(got2.len(), 129 * KIB);

    let mut link2 = send2.await.expect("send2");
    link2.close(None).await.expect("关闭桥 2");
    let end2 = timeout(Duration::from_secs(2), bridge2)
        .await
        .expect("桥 2 退出超时")
        .expect("桥 2 任务");
    assert_eq!(end2.reason, "link_close");
    assert_eq!(
        quota.available_global(),
        256 * KIB,
        "全部结束后配额必须 100% 归还"
    );
}

#[test]
fn multi_4mib_messages_advance_concurrently_without_starving_small_or_jumbo() {
    const MIB: usize = 1024 * 1024;
    const CHUNK: usize = 64 * 1024;
    let quota = InflightQuota::default();
    let initial = quota.available_global();
    assert_eq!(initial, 64 * MIB);

    // 1. 6 路 4 MiB 大消息同时推进（合计 24 MiB <= medium_limit），全程不抢占巨型槽。
    let mut medium_msgs = Vec::new();
    for m in 0..6 {
        let mut msg: Option<QuotaPermit> = None;
        let mut cur_bytes = 0usize;
        let mut cur_small = 0usize;
        let mut cur_medium = 0usize;
        for _ in 0..(4 * MIB / CHUNK) {
            let (p, prom) = quota
                .try_acquire_frame(CHUNK, cur_bytes, cur_small, cur_medium, false)
                .unwrap_or_else(|| panic!("第 {m} 路 4 MiB 不应被单槽阻塞"));
            assert_ne!(prom, Promotion::ToJumbo, "4 MiB 不应抢占巨型槽");
            cur_bytes += p.bytes_len();
            match prom {
                Promotion::None => {
                    cur_small += p.small_len();
                    cur_medium += p.medium_len();
                }
                Promotion::ToMedium => {
                    cur_medium += cur_small + p.medium_len();
                    cur_small = 0;
                    if let Some(existing) = msg.as_mut() {
                        existing.mark_promoted_to_medium();
                    }
                }
                Promotion::ToJumbo => unreachable!(),
            }
            if let Some(existing) = msg.as_mut() {
                existing.merge(p);
            } else {
                msg = Some(p);
            }
        }
        medium_msgs.push(msg.expect("permit"));
    }
    assert_eq!(quota.available_global(), 40 * MIB);

    // 2. 即使中大池占满 24 MiB，4 MiB 小消息预留区仍畅通无阻。
    let mut small_msgs = Vec::new();
    for _ in 0..4 {
        let (p, prom) = quota
            .try_acquire_frame(MIB, 0, 0, 0, false)
            .expect("small_headroom 4 MiB 必须保留给小消息");
        assert_eq!(prom, Promotion::None);
        small_msgs.push(p);
    }
    assert_eq!(quota.available_global(), 36 * MIB);

    // 3. 此时仍可同时容纳 1 条完整的 36 MiB 巨型消息（无死锁、无超额）。
    let (mut jumbo, j_prom) = quota
        .try_acquire_frame(CHUNK, MIB, 0, 0, false)
        .expect("36 MiB 巨型预留区应可用");
    assert_eq!(j_prom, Promotion::ToJumbo);
    for _ in 0..((36 * MIB / CHUNK) - 1) {
        let (p, prom) = quota
            .try_acquire_frame(CHUNK, jumbo.bytes_len(), 0, 0, true)
            .expect("巨型槽持有期间后续分片必成功");
        assert_eq!(prom, Promotion::None);
        jumbo.merge(p);
    }
    assert_eq!(quota.available_global(), 0);
    drop(jumbo);
    drop(small_msgs);
    drop(medium_msgs);
    assert_eq!(
        quota.available_global(),
        initial,
        "释放后配额必须 100% 归还"
    );
}

fn incompressible_4mib(seed: u64) -> Bytes {
    let mut state = seed;
    let mut buf = vec![0u8; 4 * 1024 * 1024 + 29];
    for b in &mut buf {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (state >> 56) as u8;
    }
    Bytes::from(buf)
}

#[tokio::test]
async fn relay_end_to_end_bidirectional_4mib_with_frame_gate_and_defer_close() {
    use mesh_transport::shared::{DeferCloseStream, ws_config};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::{client_async_with_config, tungstenite::Message};

    use crate::relay::{RelayConfig, serve};

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(serve(listener, RelayConfig::default()));

    async fn connect_gated(
        url: String,
    ) -> (
        futures_util::stream::SplitSink<WebSocketStream<DeferCloseStream<TcpStream>>, Message>,
        futures_util::stream::SplitStream<WebSocketStream<DeferCloseStream<TcpStream>>>,
        mesh_transport::shared::DeferCloseControl,
    ) {
        let req =
            tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(url)
                .expect("req");
        let host = req.uri().host().expect("host");
        let port = req.uri().port_u16().expect("port");
        let tcp = TcpStream::connect((host, port)).await.expect("tcp");
        let (mut ws, _) =
            client_async_with_config(req, DeferCloseStream::new(tcp), Some(ws_config()))
                .await
                .expect("ws");
        ws.get_mut().activate();
        let ctrl = ws.get_ref().control();
        let (tx, rx) = ws.split();
        (tx, rx, ctrl)
    }

    let (mut hub_ctrl_tx, mut hub_ctrl_rx, _) =
        connect_gated(format!("ws://{addr}/hub?node_id=bidi-4m")).await;
    let (mut link_tx, mut link_rx, link_ctrl) =
        connect_gated(format!("ws://{addr}/link?node_id=bidi-4m")).await;
    let notice = timeout(Duration::from_secs(2), hub_ctrl_rx.next())
        .await
        .expect("notice timeout")
        .expect("notice")
        .expect("ok");
    let cid = serde_json::from_str::<serde_json::Value>(notice.to_text().expect("text"))
        .expect("json")["conn_id"]
        .as_str()
        .expect("cid")
        .to_owned();
    let (mut bridge_tx, mut bridge_rx, bridge_ctrl) =
        connect_gated(format!("ws://{addr}/bridge?conn_id={cid}")).await;
    hub_ctrl_tx
        .send(Message::Text(
            serde_json::json!({"type": "unlock", "conn_id": cid})
                .to_string()
                .into(),
        ))
        .await
        .expect("unlock");
    let _ack = timeout(Duration::from_secs(2), hub_ctrl_rx.next())
        .await
        .expect("ack timeout")
        .expect("ack")
        .expect("ok");

    let link_payload = incompressible_4mib(0x1234_5678_9ABC_DEF0);
    let hub_payload = incompressible_4mib(0xFEDC_BA98_7654_3210);
    let (link_exp, hub_exp) = (link_payload.clone(), hub_payload.clone());

    timeout(Duration::from_secs(10), async {
        let send_l = tokio::spawn(async move {
            let _g = link_ctrl.try_enter_send().expect("link defer");
            send_fragmented(&mut link_tx, link_payload, Data::Binary)
                .await
                .expect("link send 4m");
            link_tx
        });
        let send_h = tokio::spawn(async move {
            let _g = bridge_ctrl.try_enter_send().expect("hub defer");
            send_fragmented(&mut bridge_tx, hub_payload, Data::Binary)
                .await
                .expect("hub send 4m");
            bridge_tx
        });
        let recv_l = tokio::spawn(async move {
            loop {
                match link_rx.next().await {
                    Some(Ok(Message::Binary(b))) => break b,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    other => panic!("link 意外帧: {other:?}"),
                }
            }
        });
        let recv_h = tokio::spawn(async move {
            loop {
                match bridge_rx.next().await {
                    Some(Ok(Message::Binary(b))) => break b,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    other => panic!("hub 意外帧: {other:?}"),
                }
            }
        });

        let got_l = recv_l.await.expect("join recv_l");
        let got_h = recv_h.await.expect("join recv_h");
        assert_eq!(got_l, hub_exp);
        assert_eq!(got_h, link_exp);
        let mut link_tx = send_l.await.expect("join send_l");
        let _bridge_tx = send_h.await.expect("join send_h");
        let _ = link_tx.close().await;
    })
    .await
    .expect("WsChannel 语义端到端经 wss-relay(含 FrameGate) 双向并发 4 MiB 传输绝不得死锁");

    server.abort();
}

#[tokio::test]
async fn zero_byte_data_frame_does_not_deduct_jumbo_reserve_when_shared_pool_full() {
    use crate::frame_gate::FrameGate;
    use crate::pipe::pipe_bidirectional_gated;
    use mesh_transport::shared::{MAX_WS_FRAME_BYTES, MAX_WS_MESSAGE_BYTES};

    let quota = InflightQuota::default();
    let jumbo_reserve = MAX_WS_MESSAGE_BYTES;
    let shared_limit = DEFAULT_GLOBAL_INFLIGHT_BYTES - jumbo_reserve;
    let medium_cap = (shared_limit - 4 * 1024 * 1024) / 3;
    // 用 3 条中大池 + 1 条 4 MiB（凑满 28 MiB 共享池），确保 available 精确等于 36 MiB jumbo_reserve。
    let mut holders = Vec::new();
    let mut small_used = 0usize;
    let mut medium_used = 0usize;
    let mut remaining = shared_limit;
    for chunk in [
        medium_cap,
        medium_cap,
        medium_cap,
        DEFAULT_DIR_INFLIGHT_BYTES,
        DEFAULT_DIR_INFLIGHT_BYTES,
        DEFAULT_DIR_INFLIGHT_BYTES,
        DEFAULT_DIR_INFLIGHT_BYTES,
    ] {
        let take = chunk.min(remaining);
        if take == 0 {
            continue;
        }
        let (p, _) = quota
            .try_acquire_frame(take, 0, 0, 0, false)
            .expect("fill shared pool");
        small_used += p.small_len();
        medium_used += p.medium_len();
        remaining -= take;
        holders.push(p);
    }
    assert_eq!(remaining, 0);
    assert_eq!(
        quota.debug_state(),
        (jumbo_reserve, small_used, medium_used, false)
    );

    // 直接调用 try_acquire(0) 必须返回零成本令牌且不碰 available / jumbo_reserve。
    let zero_permit = quota.try_acquire(0).expect("zero permit");
    assert_eq!(zero_permit.bytes_len(), 0);
    assert_eq!(
        quota.debug_state(),
        (jumbo_reserve, small_used, medium_used, false)
    );
    drop(zero_permit);

    // 经 FrameGate::data + pipe_bidirectional_gated 转发独立 0 字节 FIN=1 数据帧，绝不挤占 jumbo_reserve。
    let (link_cli, link_raw) = duplex(16 * 1024);
    let (hub_cli, hub_raw) = duplex(16 * 1024);
    let (link_gate, link_handle) = FrameGate::data(
        link_raw,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
    );
    let (hub_gate, hub_handle) = FrameGate::data(
        hub_raw,
        quota.clone(),
        MAX_WS_FRAME_BYTES,
        MAX_WS_MESSAGE_BYTES,
    );
    let link_gate = link_gate.skip_handshake_for_test();
    let hub_gate = hub_gate.skip_handshake_for_test();
    let (link_ws, hub_ws) = (
        WebSocketStream::from_raw_socket(link_gate, Role::Server, None).await,
        WebSocketStream::from_raw_socket(hub_gate, Role::Server, None).await,
    );
    let (mut link_peer, mut hub_peer) = (
        WebSocketStream::from_raw_socket(link_cli, Role::Client, None).await,
        WebSocketStream::from_raw_socket(hub_cli, Role::Client, None).await,
    );
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let bridge = tokio::spawn(pipe_bidirectional_gated(
        link_ws,
        hub_ws,
        Vec::new(),
        quota.clone(),
        shutdown_rx,
        link_handle,
        hub_handle,
    ));

    link_peer
        .send(Message::Binary(Bytes::new()))
        .await
        .expect("send empty binary");
    let got = timeout(Duration::from_secs(2), hub_peer.next())
        .await
        .expect("recv empty binary timeout")
        .expect("stream item")
        .expect("ok frame");
    assert_eq!(got, Message::Binary(Bytes::new()));
    assert_eq!(
        quota.debug_state(),
        (jumbo_reserve, small_used, medium_used, false),
        "0 字节数据帧绝不得从 jumbo_reserve 扣减 1 字节"
    );

    let _ = shutdown_tx.send(true);
    let _ = timeout(Duration::from_secs(2), bridge)
        .await
        .expect("bridge shutdown timeout");
    drop(holders);
    assert_eq!(
        quota.debug_state(),
        (DEFAULT_GLOBAL_INFLIGHT_BYTES, 0, 0, false)
    );
}

#[tokio::test]
async fn promotion_to_jumbo_notifies_waiters_blocked_on_shared_pool() {
    const MIB: usize = 1024 * 1024;
    const CHUNK: usize = 64 * 1024;
    let quota = InflightQuota::default();

    // 占满整个 28 MiB 共享池：3 条 8 MiB 中大池消息 + 4 条 1 MiB 小池消息。
    let mut medium_holder = None;
    let mut others = Vec::new();
    for m in 0..3 {
        let mut msg: Option<QuotaPermit> = None;
        let (mut bytes, mut small, mut medium) = (0usize, 0usize, 0usize);
        for _ in 0..(8 * MIB / CHUNK) {
            let (p, prom) = quota
                .try_acquire_frame(CHUNK, bytes, small, medium, false)
                .expect("fill medium");
            bytes += p.bytes_len();
            match prom {
                Promotion::None => {
                    small += p.small_len();
                    medium += p.medium_len();
                }
                Promotion::ToMedium => {
                    medium += small + p.medium_len();
                    small = 0;
                    if let Some(cur) = msg.as_mut() {
                        cur.mark_promoted_to_medium();
                    }
                }
                Promotion::ToJumbo => unreachable!(),
            }
            if let Some(cur) = msg.as_mut() {
                cur.merge(p);
            } else {
                msg = Some(p);
            }
        }
        if m == 0 {
            medium_holder = msg;
        } else {
            others.push(msg.expect("medium permit"));
        }
    }
    for _ in 0..4 {
        let (p, prom) = quota
            .try_acquire_frame(MIB, 0, 0, 0, false)
            .expect("fill small headroom");
        assert_eq!(prom, Promotion::None);
        others.push(p);
    }
    assert!(
        quota.try_acquire_frame(CHUNK, 0, 0, 0, false).is_none(),
        "共享池已满时小帧申请必须等待"
    );

    // 启动等待小帧配额的任务，先注册并激活 notified_owned 再发就绪信号。
    let (armed_tx, armed_rx) = tokio::sync::oneshot::channel::<()>();
    let wait_quota = quota.clone();
    let waiter = tokio::spawn(async move {
        let mut notified = Box::pin(wait_quota.notified_owned());
        notified.as_mut().enable();
        assert!(
            wait_quota
                .try_acquire_frame(CHUNK, 0, 0, 0, false)
                .is_none()
        );
        let _ = armed_tx.send(());
        notified.await;
        wait_quota
            .try_acquire_frame(CHUNK, 0, 0, 0, false)
            .expect("ToJumbo 释放中大池字节后等待者必须立即获取小帧配额")
    });
    armed_rx.await.expect("waiter armed");

    // 其中一条 8 MiB 中大消息收到下一片触发 ToJumbo，释放 8 MiB medium_used 并唤醒等待者。
    let mut jumbo = medium_holder.expect("medium_holder");
    let (p, prom) = quota
        .try_acquire_frame(
            CHUNK,
            jumbo.bytes_len(),
            jumbo.small_len(),
            jumbo.medium_len(),
            jumbo.holds_jumbo(),
        )
        .expect("promote to jumbo");
    assert_eq!(prom, Promotion::ToJumbo);
    jumbo.mark_promoted_to_jumbo();
    jumbo.merge(p);

    let (small_permit, small_prom) = timeout(Duration::from_secs(1), waiter)
        .await
        .expect("ToJumbo 必须及时唤醒共享池等待者")
        .expect("join waiter");
    assert_eq!(small_prom, Promotion::None);
    assert_eq!(small_permit.bytes_len(), CHUNK);

    drop(small_permit);
    drop(jumbo);
    drop(others);
    assert_eq!(
        quota.debug_state(),
        (DEFAULT_GLOBAL_INFLIGHT_BYTES, 0, 0, false)
    );
}
