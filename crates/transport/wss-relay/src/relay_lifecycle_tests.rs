//! 中继 Hub 代际隔离、孤儿 Link 回收、槽位拆分、Unlock 长度防御与停机竞态单元测试。

use super::handlers::{claim_bridge_waiter, handle_hub};
use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn oversized_unlock_conn_id_is_ignored_without_breaking_hub_control() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(serve(listener, RelayConfig::default()));

    let (mut ctrl, _) = connect_async(format!("ws://{addr}/hub?node_id=hub-unlock-len"))
        .await
        .expect("hub connect");
    // 构造接近 16 KiB 的非法 Unlock（若原样回显 UnlockAck 会超 16 KiB 击穿控制通道）。
    let huge_id = "a".repeat(16_000);
    let huge_cmd = serde_json::json!({"type": "unlock", "conn_id": huge_id});
    assert!(huge_cmd.to_string().len() < 16 * 1024);
    ctrl.send(Message::Text(huge_cmd.to_string().into()))
        .await
        .expect("send huge unlock");

    // 紧随其后发送合法 Unlock，必须仍能正常收到 UnlockAck（证明控制通道未被击穿）。
    ctrl.send(Message::Text(
        r#"{"type":"unlock","conn_id":"missing-ok"}"#.into(),
    ))
    .await
    .expect("send valid unlock");
    let ack = tokio::time::timeout(Duration::from_secs(2), ctrl.next())
        .await
        .expect("等待正常回执超时")
        .expect("控制通道不应断开")
        .expect("读取回执");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(ack.to_text().expect("text")).expect("json"),
        serde_json::json!({"type": "unlock_ack", "conn_id": "missing-ok", "ok": false})
    );
    server.abort();
}

#[tokio::test]
async fn hub_replacement_cancels_orphan_pending_links_and_blocks_stale_bridge() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(serve(listener, RelayConfig::default()));

    tokio::time::timeout(Duration::from_secs(4), async {
        let hub_url = format!("ws://{addr}/hub?node_id=node-gen");
        let (mut old_hub, _) = connect_async(&hub_url).await.expect("old hub");

        // 发起 4 条尚未建桥的孤儿 Link，记录其中第一条的 conn_id。
        let mut links = Vec::new();
        let mut stale_conn_id = None;
        for i in 0..4 {
            let (link_ws, _) = connect_async(format!("ws://{addr}/link?node_id=node-gen"))
                .await
                .expect("link connect");
            let notice = old_hub.next().await.expect("notice").expect("ok");
            let parsed: serde_json::Value =
                serde_json::from_str(notice.to_text().expect("text")).expect("json");
            let cid = parsed["conn_id"].as_str().expect("conn_id").to_owned();
            if i == 0 {
                stale_conn_id = Some(cid);
            }
            links.push(link_ws);
        }
        let stale_cid = stale_conn_id.expect("stale conn_id");

        // 新 Hub 顶替旧 Hub：4 条孤儿 Link 应立即被关闭并释放槽位，不等 10s 超时。
        let (mut new_hub, _) = connect_async(&hub_url).await.expect("new hub");
        for mut link in links {
            let got = tokio::time::timeout(Duration::from_secs(1), link.next())
                .await
                .expect("孤儿 Link 必须在替换后立即关闭")
                .transpose()
                .ok()
                .flatten();
            assert!(
                matches!(got, None | Some(Message::Close(_))),
                "孤儿 Link 应收到关闭帧，实际: {got:?}"
            );
        }

        // 旧 Hub 试图凭接管前收到的 conn_id 经 /bridge 劫持连接，必须被拒绝关闭。
        let (mut stale_bridge, _) =
            connect_async(format!("ws://{addr}/bridge?conn_id={stale_cid}"))
                .await
                .expect("stale bridge ws");
        assert!(matches!(
            stale_bridge.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));

        // 新 Hub 应能立即正常接入新 Link 并完成建桥转发。
        let (mut fresh_link, _) = connect_async(format!("ws://{addr}/link?node_id=node-gen"))
            .await
            .expect("fresh link");
        let notice = new_hub.next().await.expect("new notice").expect("ok");
        let cid = serde_json::from_str::<serde_json::Value>(notice.to_text().expect("text"))
            .expect("json")["conn_id"]
            .as_str()
            .expect("cid")
            .to_owned();
        let (mut fresh_bridge, _) = connect_async(format!("ws://{addr}/bridge?conn_id={cid}"))
            .await
            .expect("fresh bridge");
        fresh_link
            .send(Message::text("ok-new"))
            .await
            .expect("send");
        assert_eq!(
            fresh_bridge.next().await.transpose().expect("recv"),
            Some(Message::text("ok-new"))
        );
    })
    .await
    .expect("Hub 代际隔离与孤儿回收超时");

    server.abort();
}

#[tokio::test]
async fn bridge_rejects_mismatched_hub_generation_directly() {
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::Role;

    let state = Arc::new(RelayState::new(RelayConfig::default()));
    let (h_io, _h_peer) = tokio::io::duplex(64);
    let h_ws = WebSocketStream::from_raw_socket(h_io, Role::Server, None).await;
    let h_slot = Arc::clone(&state.hub_control_slots)
        .try_acquire_owned()
        .expect("hub slot");
    let hub_task = handle_hub(h_ws, "gen-hub".into(), Some(h_slot), Arc::clone(&state));
    tokio::pin!(hub_task);
    assert!(futures_util::poll!(&mut hub_task).is_pending());

    let (waiter_tx, _waiter_rx) = oneshot::channel();
    let guard = Arc::new(IpGuard::default());
    let ip_permit = guard
        .try_enter_link("198.51.100.9".parse().expect("ip"))
        .expect("ip permit");
    state.lock_links().insert(
        "stale-gen-conn".into(),
        ActiveLink {
            node_id: "gen-hub".into(),
            hub_gen: 0, // 故意伪造旧代际
            waiter: Some(waiter_tx),
            budget: Arc::new(AtomicUsize::new(1024)),
            unauth: ip_permit.unauth_lease(),
        },
    );
    let Err(err) = claim_bridge_waiter(&state, "stale-gen-conn") else {
        panic!("旧代际 conn_id 必须拒绝建桥");
    };
    assert!(err.contains("代际已失效"), "实际错误: {err}");
}

#[tokio::test]
async fn hub_reconnect_succeeds_even_when_all_bridge_slots_are_exhausted() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let state = Arc::new(RelayState::new(RelayConfig::default()));

    // 确认 /hub 与 /bridge 信号量完全独立：耗尽全部 bridge_slots 后，hub_control_slots 仍完好可用。
    let mut held_bridges = Vec::new();
    while let Ok(p) = Arc::clone(&state.bridge_slots).try_acquire_owned() {
        held_bridges.push(p);
    }
    assert_eq!(held_bridges.len(), MAX_HUB_BRIDGE_CONNS);
    assert!(
        Arc::clone(&state.hub_control_slots)
            .try_acquire_owned()
            .is_ok()
    );
    drop(held_bridges);

    // 同 node_id 重连可在无额外槽位时接管旧槽位。
    let (h1, _h1p) = tokio::io::duplex(64);
    let (h2, _h2p) = tokio::io::duplex(64);
    let ws1 = tokio_tungstenite::WebSocketStream::from_raw_socket(
        h1,
        tokio_tungstenite::tungstenite::protocol::Role::Server,
        None,
    )
    .await;
    let ws2 = tokio_tungstenite::WebSocketStream::from_raw_socket(
        h2,
        tokio_tungstenite::tungstenite::protocol::Role::Server,
        None,
    )
    .await;
    let mut held_hubs = Vec::new();
    let slot1 = Arc::clone(&state.hub_control_slots)
        .try_acquire_owned()
        .expect("slot1");
    while let Ok(p) = Arc::clone(&state.hub_control_slots).try_acquire_owned() {
        held_hubs.push(p);
    }
    assert_eq!(state.hub_control_slots.available_permits(), 0);
    let t1 = handle_hub(ws1, "full-hub".into(), Some(slot1), Arc::clone(&state));
    tokio::pin!(t1);
    assert!(futures_util::poll!(&mut t1).is_pending());

    // incoming_slot = None 表示槽位已满时的同 node_id 顶替重连，必须成功继承旧槽位并踢掉旧连接。
    let t2 = handle_hub(ws2, "full-hub".into(), None, Arc::clone(&state));
    tokio::pin!(t2);
    assert!(futures_util::poll!(&mut t2).is_pending());
    tokio::time::timeout(Duration::from_secs(1), t1)
        .await
        .expect("旧 Hub 应被踢下线")
        .expect("t1 ok");
    assert_eq!(state.hub_control_slots.available_permits(), 0);
    drop(held_hubs);

    // 同时验证端到端监听未受影响。
    let server = tokio::spawn(serve(listener, RelayConfig::default()));
    let (_ctrl, _) = connect_async(format!("ws://{addr}/hub?node_id=smoke"))
        .await
        .expect("hub smoke");
    server.abort();
}

#[tokio::test]
async fn blocked_control_write_exits_immediately_on_shutdown() {
    let state = Arc::new(RelayState::new(RelayConfig::default()));
    let mut shutdown_rx = state.shutdown.subscribe();
    let started = Instant::now();
    let trigger = {
        let tx = state.shutdown.clone();
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            let _ = tx.send(true);
        })
    };
    let ok = handlers::control_write(
        std::future::pending::<Result<(), std::io::Error>>(),
        &mut shutdown_rx,
    )
    .await;
    assert!(!ok);
    trigger.await.expect("trigger");
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "停机必须立即打断阻塞 control_write，耗时: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn unlock_before_bridge_is_rejected_and_preserves_budget_and_unauth_lease() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(serve(listener, RelayConfig::default()));

    tokio::time::timeout(Duration::from_secs(4), async {
        let (mut hub_ctrl, _) = connect_async(format!("ws://{addr}/hub?node_id=pre-bridge-hub"))
            .await
            .expect("hub connect");
        let (mut link_ws, _) = connect_async(format!("ws://{addr}/link?node_id=pre-bridge-hub"))
            .await
            .expect("link connect");
        let notice = hub_ctrl.next().await.expect("notice").expect("ok");
        let cid = serde_json::from_str::<serde_json::Value>(notice.to_text().expect("text"))
            .expect("json")["conn_id"]
            .as_str()
            .expect("cid")
            .to_owned();

        // /bridge 尚未建立时提前发送 unlock：必须返回 ok=false，且不得放开 48 KiB 预建桥读限额。
        let cmd = serde_json::json!({"type": "unlock", "conn_id": cid});
        hub_ctrl
            .send(Message::Text(cmd.to_string().into()))
            .await
            .expect("send early unlock");
        let ack = hub_ctrl.next().await.expect("ack").expect("ok");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(ack.to_text().expect("text")).expect("json"),
            serde_json::json!({"type": "unlock_ack", "conn_id": cid, "ok": false})
        );

        // 验证预建桥 48 KiB 限额仍生效：向尚未建桥的 /link 灌入 96 KiB 必须被断开。
        let _ = link_ws.send(Message::binary(vec![0x5Au8; 96 * 1024])).await;
        let ended = tokio::time::timeout(Duration::from_secs(2), link_ws.next())
            .await
            .expect("超限 Link 应被立即断开");
        assert!(
            matches!(ended, None | Some(Err(_) | Ok(Message::Close(_)))),
            "预建桥超限 Link 不应继续存活: {ended:?}"
        );

        // 再建一条正常 Link 并先完成 /bridge，此时 unlock 必须返回 ok=true。
        let (mut link2, _) = connect_async(format!("ws://{addr}/link?node_id=pre-bridge-hub"))
            .await
            .expect("link2");
        let notice2 = hub_ctrl.next().await.expect("notice2").expect("ok");
        let cid2 = serde_json::from_str::<serde_json::Value>(notice2.to_text().expect("text"))
            .expect("json")["conn_id"]
            .as_str()
            .expect("cid2")
            .to_owned();
        let (mut bridge2, _) = connect_async(format!("ws://{addr}/bridge?conn_id={cid2}"))
            .await
            .expect("bridge2");
        hub_ctrl
            .send(Message::Text(
                serde_json::json!({"type": "unlock", "conn_id": cid2})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("send unlock after bridge");
        let ack2 = hub_ctrl.next().await.expect("ack2").expect("ok");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(ack2.to_text().expect("text")).expect("json"),
            serde_json::json!({"type": "unlock_ack", "conn_id": cid2, "ok": true})
        );
        // 放行后 96 KiB 载荷应经标准 64 KiB 分片正常透传。
        let payload = vec![0xA5u8; 96 * 1024];
        mesh_transport::shared::send_fragmented(
            &mut link2,
            payload.clone().into(),
            tokio_tungstenite::tungstenite::protocol::frame::coding::Data::Binary,
        )
        .await
        .expect("send large");
        assert_eq!(
            bridge2.next().await.transpose().expect("recv large"),
            Some(Message::binary(payload))
        );
    })
    .await
    .expect("预建桥提前解锁回归超时");
    server.abort();
}

#[tokio::test]
async fn unlock_from_stale_hub_generation_is_rejected() {
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::Role;

    let state = Arc::new(RelayState::new(RelayConfig::default()));
    let (h1_io, h1_peer) = tokio::io::duplex(4096);
    let h1_ws = WebSocketStream::from_raw_socket(h1_io, Role::Server, None).await;
    let mut h1_client = WebSocketStream::from_raw_socket(h1_peer, Role::Client, None).await;
    let h1_slot = Arc::clone(&state.hub_control_slots)
        .try_acquire_owned()
        .expect("slot1");
    let (_tx1, rx1) = mpsc::channel(4);
    let h1_gen = state.next_hub_gen.fetch_add(1, Ordering::Relaxed);
    let h2_gen = state.next_hub_gen.fetch_add(1, Ordering::Relaxed);

    // hubs 中当前活跃代际已是 h2_gen，同时存在一条属于 h2_gen 且已建桥的活跃 Link。
    let (h2_tx, _h2_rx) = mpsc::channel(4);
    let (h2_stop, _h2_stop_rx) = oneshot::channel();
    state.lock_hubs().insert(
        "gen-unlock-hub".into(),
        HubEntry {
            generation: h2_gen,
            slot: h1_slot,
            stop: h2_stop,
            tx: h2_tx,
        },
    );
    let budget = Arc::new(AtomicUsize::new(1024));
    let guard = Arc::new(IpGuard::default());
    let ip_permit = guard
        .try_enter_link("198.51.100.12".parse().expect("ip"))
        .expect("ip permit");
    state.lock_links().insert(
        "link-on-h2".into(),
        ActiveLink {
            node_id: "gen-unlock-hub".into(),
            hub_gen: h2_gen,
            waiter: None,
            budget: Arc::clone(&budget),
            unauth: ip_permit.unauth_lease(),
        },
    );

    // 旧代际 h1_gen 的 hub_control 试图 unlock 新代际 h2_gen 的活跃 Link，必须被拒绝。
    let ctrl_state = Arc::clone(&state);
    let ctrl_task = tokio::spawn(async move {
        handlers::hub_control(h1_ws, "gen-unlock-hub", h1_gen, &ctrl_state, rx1).await;
    });
    h1_client
        .send(Message::Text(
            r#"{"type":"unlock","conn_id":"link-on-h2"}"#.into(),
        ))
        .await
        .expect("send stale unlock");
    let ack = tokio::time::timeout(Duration::from_secs(2), h1_client.next())
        .await
        .expect("ack timeout")
        .expect("ack frame")
        .expect("ok");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(ack.to_text().expect("text")).expect("json"),
        serde_json::json!({"type": "unlock_ack", "conn_id": "link-on-h2", "ok": false})
    );
    assert_eq!(budget.load(Ordering::Acquire), 1024, "预算不得被旧代际放开");
    drop(h1_client);
    let _ = tokio::time::timeout(Duration::from_secs(1), ctrl_task).await;
}

#[tokio::test]
async fn active_newer_hub_generation_can_unlock_already_bridged_link_only() {
    use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

    let state = Arc::new(RelayState::new(RelayConfig::default()));
    let (h2_io, h2_peer) = tokio::io::duplex(4096);
    let h2_ws = WebSocketStream::from_raw_socket(h2_io, Role::Server, None).await;
    let mut h2_client = WebSocketStream::from_raw_socket(h2_peer, Role::Client, None).await;
    let h2_slot = Arc::clone(&state.hub_control_slots)
        .try_acquire_owned()
        .expect("slot");
    let (_tx2, rx2) = mpsc::channel(4);
    let h1_gen = state.next_hub_gen.fetch_add(1, Ordering::Relaxed);
    let h2_gen = state.next_hub_gen.fetch_add(1, Ordering::Relaxed);
    let (h2_tx, _h2_rx) = mpsc::channel(4);
    let (h2_stop, _h2_stop_rx) = oneshot::channel();
    state.lock_hubs().insert(
        "reconn-hub".into(),
        HubEntry {
            generation: h2_gen,
            slot: h2_slot,
            stop: h2_stop,
            tx: h2_tx,
        },
    );
    let guard = Arc::new(IpGuard::default());
    let (bridged_budget, pending_budget) = (
        Arc::new(AtomicUsize::new(1024)),
        Arc::new(AtomicUsize::new(1024)),
    );
    let (waiter_tx, _waiter_rx) = oneshot::channel();
    for (cid, ip, waiter, budget) in [
        ("bridged-on-h1", "198.51.100.21", None, &bridged_budget),
        (
            "pending-on-h1",
            "198.51.100.22",
            Some(waiter_tx),
            &pending_budget,
        ),
    ] {
        let permit = guard.try_enter_link(ip.parse().expect("ip")).expect("ip");
        state.lock_links().insert(
            cid.into(),
            ActiveLink {
                node_id: "reconn-hub".into(),
                hub_gen: h1_gen,
                waiter,
                budget: Arc::clone(budget),
                unauth: permit.unauth_lease(),
            },
        );
    }
    let ctrl_state = Arc::clone(&state);
    let ctrl_task = tokio::spawn(async move {
        handlers::hub_control(h2_ws, "reconn-hub", h2_gen, &ctrl_state, rx2).await;
    });
    for (cid, expect_ok) in [("bridged-on-h1", true), ("pending-on-h1", false)] {
        let cmd = serde_json::json!({"type": "unlock", "conn_id": cid});
        h2_client
            .send(Message::Text(cmd.to_string().into()))
            .await
            .expect("send");
        let ack = tokio::time::timeout(Duration::from_secs(2), h2_client.next())
            .await
            .expect("ack timeout")
            .expect("ack frame")
            .expect("ok");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(ack.to_text().expect("text")).expect("json"),
            serde_json::json!({"type": "unlock_ack", "conn_id": cid, "ok": expect_ok})
        );
    }
    assert_eq!(bridged_budget.load(Ordering::Acquire), usize::MAX);
    assert_eq!(pending_budget.load(Ordering::Acquire), 1024);
    drop(h2_client);
    let _ = tokio::time::timeout(Duration::from_secs(1), ctrl_task).await;
}

#[tokio::test]
async fn unauth_hub_requests_do_not_consume_hub_pre_handshake_slots() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let limits = PreHandshakeLimits {
        request_line: 16,
        hub: 2,
        link: 2,
    };
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let cfg = RelayConfig {
        token: Some("super-secret-relay-token-123456".into()),
        trusted_proxies: Vec::new(),
    };
    let server = tokio::spawn(serve_inner(
        listener,
        cfg,
        ClientIpHeader::Peer,
        limits,
        async move {
            let _ = shutdown_rx.await;
        },
    ));

    // 发起 4 条（> hub 限额 2）无 Authorization 的慢速 GET /hub，绝不得占满 hub_pre_handshake_slots。
    let mut unauth_conns = Vec::new();
    for _ in 0..4 {
        let mut s = TcpStream::connect(addr).await.expect("connect unauth");
        s.write_all(b"GET /hub?node_id=attacker HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .expect("write half hub");
        unauth_conns.push(s);
    }

    // 合法携带 Bearer 口令的 /hub 连接必须依然能正常完成 101 升级，不被返回 503。
    let mut valid_hub = TcpStream::connect(addr).await.expect("connect valid");
    valid_hub
        .write_all(
            format!(
                "GET /hub?node_id=legit HTTP/1.1\r\n\
                 Host: {addr}\r\n\
                 Authorization: Bearer super-secret-relay-token-123456\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Sec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .expect("write valid hub");
    let mut resp = [0u8; 512];
    let n = tokio::time::timeout(Duration::from_secs(2), valid_hub.read(&mut resp))
        .await
        .expect("valid hub timeout")
        .expect("read ok");
    let text = std::str::from_utf8(&resp[..n]).unwrap_or("");
    assert!(
        text.starts_with("HTTP/1.1 101"),
        "未鉴权慢速请求不应耗尽 hub 预握手池，实际响应: {text}"
    );

    drop(unauth_conns);
    drop(valid_hub);
    let _ = shutdown_tx.send(());
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
}

#[tokio::test]
async fn hub_and_bridge_reject_browser_origin_even_in_anonymous_mode() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(serve(listener, RelayConfig::default()));

    for path in [
        "/hub?node_id=cswsh",
        "/bridge?conn_id=cswsh",
        "/link?node_id=cswsh",
    ] {
        let mut s = TcpStream::connect(addr).await.expect("connect");
        s.write_all(
            format!(
                "GET {path} HTTP/1.1\r\n\
                 Host: {addr}\r\n\
                 Origin: https://evil.example\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Sec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .expect("write req");
        let mut resp = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(1), s.read_to_end(&mut resp))
            .await
            .expect("origin reject timeout");
        assert!(
            resp.starts_with(b"HTTP/1.1 403"),
            "{path} 必须拒绝浏览器 Origin，实际: {}",
            String::from_utf8_lossy(&resp)
        );
    }
    server.abort();
}
