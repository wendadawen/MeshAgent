//! 中继核心单元回归测试：验证 Bearer 鉴权、拒绝 query 口令与双向密文桥接。

use super::handlers::HUB_NOTICE_QUEUE;
use super::*;
use futures_util::{SinkExt, StreamExt};
use mesh_transport::shared::RelayControlNotice;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;

fn authed_req(
    url: &str,
    secret: &str,
) -> tokio_tungstenite::tungstenite::handshake::client::Request {
    let mut req = url.into_client_request().expect("req");
    req.headers_mut().insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {secret}")).expect("hdr"),
    );
    req
}

#[tokio::test]
async fn relay_bridges_binary_frames_and_rejects_query_token() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = serve(
            listener,
            RelayConfig {
                token: Some("s3cr3t".into()),
                trusted_proxies: Vec::new(),
            },
        )
        .await;
    });

    // 1. 查询串 ?token= 必须被拒绝（防止口令进入代理访问日志）
    let query_token_res =
        connect_async(format!("ws://{addr}/hub?node_id=hub-1&token=s3cr3t")).await;
    assert!(query_token_res.is_err());

    // 2. Authorization: Bearer 合法注册 Hub
    let (mut hub_ctrl, _) = connect_async(authed_req(
        &format!("ws://{addr}/hub?node_id=hub-1"),
        "s3cr3t",
    ))
    .await
    .expect("hub connect");

    let link_task = tokio::spawn(async move {
        let (mut link_ws, _) = connect_async(format!("ws://{addr}/link?node_id=hub-1"))
            .await
            .expect("link connect");
        link_ws
            .send(Message::Binary(b"cipher-from-link".to_vec().into()))
            .await
            .expect("link send");
        let reply = link_ws.next().await.expect("some").expect("ok");
        assert_eq!(reply, Message::Binary(b"cipher-from-hub".to_vec().into()));
    });

    let notice_msg = hub_ctrl.next().await.expect("notice").expect("ok");
    let Message::Text(text) = notice_msg else {
        panic!("期望文本通知");
    };
    let parsed: serde_json::Value = serde_json::from_str(&text).expect("json");
    let conn_id = parsed["conn_id"].as_str().expect("conn_id");

    let (mut bridge_ws, _) = connect_async(authed_req(
        &format!("ws://{addr}/bridge?conn_id={conn_id}"),
        "s3cr3t",
    ))
    .await
    .expect("bridge connect");

    let got = bridge_ws.next().await.expect("frame").expect("ok");
    assert_eq!(got, Message::Binary(b"cipher-from-link".to_vec().into()));
    bridge_ws
        .send(Message::Binary(b"cipher-from-hub".to_vec().into()))
        .await
        .expect("bridge send");

    link_task.await.expect("link task");
    server.abort();
}

#[tokio::test]
async fn unlock_ack_follows_budget_release_and_reports_missing_link() {
    use mesh_transport::shared::{MAX_WS_FRAME_BYTES, send_fragmented};
    use tokio_tungstenite::tungstenite::protocol::frame::coding::Data;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("监听");
    let addr = listener.local_addr().expect("监听地址");
    let server = tokio::spawn(serve(listener, RelayConfig::default()));
    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut ctrl, _) = connect_async(format!("ws://{addr}/hub?node_id=hub-ack"))
            .await
            .expect("Hub 注册");
        ctrl.send(Message::text(r#"{"type":"unlock","conn_id":"missing"}"#))
            .await
            .expect("请求放行不存在的连接");
        let missing = ctrl.next().await.expect("缺少失败回执").expect("读取回执");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(missing.to_text().expect("文本"))
                .expect("回执"),
            serde_json::json!({"type":"unlock_ack", "conn_id":"missing", "ok":false})
        );
        let (mut link, _) = connect_async(format!("ws://{addr}/link?node_id=hub-ack"))
            .await
            .expect("Link 接入");
        let accept = ctrl.next().await.expect("缺少接入通知").expect("读取通知");
        let notice: serde_json::Value =
            serde_json::from_str(accept.to_text().expect("文本")).expect("通知");
        let id = notice["conn_id"].as_str().expect("连接编号");
        let (mut bridge, _) = connect_async(format!("ws://{addr}/bridge?conn_id={id}"))
            .await
            .expect("建桥");
        let request = serde_json::json!({"type":"unlock", "conn_id":id});
        ctrl.send(Message::text(request.to_string()))
            .await
            .expect("请求放行");
        let ack = ctrl.next().await.expect("缺少成功回执").expect("读取回执");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(ack.to_text().expect("文本")).expect("回执"),
            serde_json::json!({"type":"unlock_ack", "conn_id":id, "ok":true})
        );
        let bytes = tokio_tungstenite::tungstenite::Bytes::from(vec![7; MAX_WS_FRAME_BYTES * 2]);
        send_fragmented(&mut link, bytes.clone(), Data::Binary)
            .await
            .expect("立即发送大帧");
        assert_eq!(
            bridge.next().await.expect("大帧丢失").expect("读取大帧"),
            Message::Binary(bytes)
        );
    })
    .await
    .expect("中继放行超时");
    server.abort();
}

#[tokio::test]
async fn immediate_control_write_error_removes_hub_while_reader_is_open() {
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::Role;

    // 读端保持打开且无数据，写端固定返回 BrokenPipe，排除读到 EOF 导致退出的可能。
    let (reader, _peer) = tokio::io::duplex(128);
    let (writer, closed) = tokio::io::duplex(128);
    drop(closed);
    let ws =
        WebSocketStream::from_raw_socket(tokio::io::join(reader, writer), Role::Server, None).await;
    let state = Arc::new(RelayState::new(RelayConfig::default()));
    let slot = Arc::clone(&state.hub_control_slots)
        .try_acquire_owned()
        .expect("slot");
    let control = handle_hub(ws, "hub-fail".into(), Some(slot), Arc::clone(&state));
    tokio::pin!(control);
    assert!(futures_util::poll!(&mut control).is_pending());
    let tx = state.lock_hubs()["hub-fail"].tx.clone();
    tx.try_send("通知".into()).expect("投递通知");
    tokio::time::timeout(Duration::from_secs(1), control)
        .await
        .expect("即时写错未退出控制循环")
        .expect("控制循环收尾");
    assert!(!state.lock_hubs().contains_key("hub-fail"));
}

#[tokio::test]
async fn replacement_interrupts_a_blocked_control_write() {
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::Role;

    let state = Arc::new(RelayState::new(RelayConfig::default()));
    let (old, _old_peer) = tokio::io::duplex(32);
    let (new, _new_peer) = tokio::io::duplex(32);
    let old = WebSocketStream::from_raw_socket(old, Role::Server, None).await;
    let new = WebSocketStream::from_raw_socket(new, Role::Server, None).await;
    let slot1 = Arc::clone(&state.hub_control_slots)
        .try_acquire_owned()
        .expect("slot1");
    let slot2 = Arc::clone(&state.hub_control_slots)
        .try_acquire_owned()
        .expect("slot2");
    let first = handle_hub(old, "重复节点".into(), Some(slot1), Arc::clone(&state));
    tokio::pin!(first);
    assert!(futures_util::poll!(&mut first).is_pending());
    // 故意保留旧发送端，且让写入卡在满管道上。仅依赖 rx.recv() 返回 None 无法退出。
    let old_tx = state.lock_hubs()["重复节点"].tx.clone();
    old_tx.try_send("a".repeat(128)).expect("通知旧 Hub");
    assert!(futures_util::poll!(&mut first).is_pending());
    assert_eq!(old_tx.capacity(), HUB_NOTICE_QUEUE);
    let second = handle_hub(new, "重复节点".into(), Some(slot2), Arc::clone(&state));
    tokio::pin!(second);
    assert!(futures_util::poll!(&mut second).is_pending());
    tokio::time::timeout(Duration::from_secs(1), first)
        .await
        .expect("旧控制任务未被中止")
        .expect("旧控制任务退出");
    assert!(old_tx.is_closed());
    assert!(!state.lock_hubs()["重复节点"].tx.is_closed());
}

#[tokio::test]
async fn replacement_preserves_authenticated_bridge_but_serve_abort_closes_it() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("监听");
    let addr = listener.local_addr().expect("地址");
    let server = tokio::spawn(serve(listener, RelayConfig::default()));
    tokio::time::timeout(Duration::from_secs(4), async {
        let hub = format!("ws://{addr}/hub?node_id=existing");
        let (mut old, _) = connect_async(&hub).await.expect("旧控制通道");
        let (mut link, _) = connect_async(format!("ws://{addr}/link?node_id=existing"))
            .await
            .expect("Link 接入");
        let notice = old.next().await.expect("接入通知").expect("读取通知");
        let notice: serde_json::Value =
            serde_json::from_str(notice.to_text().expect("文本")).expect("通知");
        let id = notice["conn_id"].as_str().expect("连接编号");
        let (mut bridge, _) = connect_async(format!("ws://{addr}/bridge?conn_id={id}"))
            .await
            .expect("建桥");
        let unlock = serde_json::json!({"type":"unlock", "conn_id":id});
        old.send(Message::text(unlock.to_string()))
            .await
            .expect("请求放行");
        let ack = old.next().await.expect("放行回执").expect("读取回执");
        assert!(matches!(
            serde_json::from_str(ack.to_text().expect("文本")),
            Ok(RelayControlNotice::UnlockAck { ok: true, .. })
        ));
        let (mut new, _) = connect_async(&hub).await.expect("新控制通道");
        assert!(matches!(
            old.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));
        link.send(Message::text("仍可用")).await.expect("桥接发送");
        assert_eq!(
            bridge.next().await.transpose().expect("桥接接收"),
            Some(Message::text("仍可用"))
        );

        server.abort();
        assert!(server.await.expect_err("服务应已取消").is_cancelled());
        for socket in [&mut link, &mut bridge, &mut new] {
            assert!(matches!(
                socket.next().await,
                None | Some(Err(_) | Ok(Message::Close(_)))
            ));
        }
    })
    .await
    .expect("中继退出后仍有遗留连接");
}

#[tokio::test]
async fn health_endpoint_complies_with_get_head_and_rejects_absolute_form() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("监听");
    let addr = listener.local_addr().expect("地址");
    let server = tokio::spawn(serve(listener, RelayConfig::default()));

    async fn http_raw(addr: SocketAddr, req: &[u8]) -> String {
        let mut s = TcpStream::connect(addr).await.expect("connect");
        s.write_all(req).await.expect("write");
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut buf))
            .await
            .expect("读取 HTTP 响应超时")
            .expect("read");
        String::from_utf8(buf).expect("utf8")
    }

    let get_resp = http_raw(addr, b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert_eq!(
        get_resp,
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
    );

    // HEAD /health 不得携带响应体（保持 Content-Length: 2 与 GET 一致）
    let head_resp = http_raw(
        addr,
        b"HEAD /health?probe=1 HTTP/1.1\r\nHost: localhost\r\n\r\n",
    )
    .await;
    assert_eq!(
        head_resp,
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n"
    );

    let bad_resp = http_raw(
        addr,
        b"GET http://evil.example/hub HTTP/1.1\r\nHost: evil.example\r\n\r\n",
    )
    .await;
    assert!(bad_resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));

    // 超 256 字节请求头的 GET/HEAD /health 与 400 响应在关闭前吸收完请求头，不得触发 TCP RST。
    let pad = "a".repeat(2048);
    let large_get = format!(
        "GET /health HTTP/1.1\r\nHost: localhost\r\nX-Probe-Pad: {pad}\r\nUser-Agent: health-checker/1.0\r\n\r\n"
    );
    assert_eq!(
        http_raw(addr, large_get.as_bytes()).await,
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
    );
    let large_head =
        format!("HEAD /health HTTP/1.1\r\nHost: localhost\r\nX-Probe-Pad: {pad}\r\n\r\n");
    assert_eq!(
        http_raw(addr, large_head.as_bytes()).await,
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n"
    );
    let large_bad = format!(
        "GET http://evil.example/hub HTTP/1.1\r\nHost: evil.example\r\nX-Pad: {pad}\r\n\r\n"
    );
    assert!(
        http_raw(addr, large_bad.as_bytes())
            .await
            .starts_with("HTTP/1.1 400 Bad Request\r\n")
    );

    server.abort();
}

#[tokio::test]
async fn link_pre_handshake_flood_does_not_block_health_hub_or_bridge() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("监听");
    let addr = listener.local_addr().expect("地址");
    let limits = PreHandshakeLimits {
        request_line: 16,
        hub: 4,
        link: 2,
    };
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(serve_inner(
        listener,
        RelayConfig::default(),
        ClientIpHeader::Peer,
        limits,
        async move {
            let _ = shutdown_rx.await;
        },
    ));

    // 用两条半开 /link 握手占满 link_pre_handshake_slots（不发送 \r\n\r\n 保持挂起）。
    let mut stalled = Vec::new();
    for _ in 0..2 {
        let mut s = TcpStream::connect(addr)
            .await
            .expect("connect stalled link");
        s.write_all(b"GET /link?node_id=h1 HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .expect("write partial link");
        stalled.push(s);
    }

    // 确定性等待两条半开连接真正进入 link 预握手池（第 3 条 /link 立即返回 503）。
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let mut probe = TcpStream::connect(addr).await.expect("probe link");
            probe
                .write_all(b"GET /link?node_id=h1 HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .expect("write probe");
            let mut resp = Vec::new();
            let _ = probe.read_to_end(&mut resp).await;
            if String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 503 ") {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("等待 /link 预握手配额池打满超时");

    // 此时 /health 仍必须秒回 200 OK，/hub 与 /bridge 使用独立预握手池不受 /link 泛洪阻断。
    let mut health = TcpStream::connect(addr).await.expect("health tcp");
    health
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("write health");
    let mut hbuf = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), health.read_to_end(&mut hbuf))
        .await
        .expect("health timeout")
        .expect("health read");
    assert!(String::from_utf8_lossy(&hbuf).ends_with("\r\n\r\nok"));

    let (mut hub_ctrl, _) = tokio::time::timeout(
        Duration::from_secs(2),
        connect_async(format!("ws://{addr}/hub?node_id=h1")),
    )
    .await
    .expect("/hub 握手超时")
    .expect("/hub 必须独立于 /link 预握手池正常接入");

    // /bridge 也归属 Hub 预握手池，不会返回 503（即使 conn_id 尚未登记也能完成 WS 握手校验）。
    let (mut bridge_ws, _) = tokio::time::timeout(
        Duration::from_secs(2),
        connect_async(format!("ws://{addr}/bridge?conn_id=unknown-conn")),
    )
    .await
    .expect("/bridge 握手超时")
    .expect("/bridge 必须独立于 /link 预握手池通过握手");
    let _ = bridge_ws.next().await;

    drop(stalled);
    let _ = hub_ctrl.close(None).await;
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("优雅退出超时")
        .expect("join")
        .expect("serve ok");
}

#[tokio::test]
async fn graceful_shutdown_stops_accept_and_sends_ws_close_to_active_peers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("监听");
    let addr = listener.local_addr().expect("地址");
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(serve_with_shutdown(
        listener,
        RelayConfig::default(),
        ClientIpHeader::Peer,
        async move {
            let _ = shutdown_rx.await;
        },
    ));

    let (mut hub_ctrl, _) = connect_async(format!("ws://{addr}/hub?node_id=graceful"))
        .await
        .expect("hub");
    let (mut link_ws, _) = connect_async(format!("ws://{addr}/link?node_id=graceful"))
        .await
        .expect("link");
    let notice = hub_ctrl.next().await.expect("notice").expect("ok");
    let parsed: serde_json::Value =
        serde_json::from_str(notice.to_text().expect("text")).expect("json");
    let conn_id = parsed["conn_id"].as_str().expect("conn_id");
    let (mut bridge_ws, _) = connect_async(format!("ws://{addr}/bridge?conn_id={conn_id}"))
        .await
        .expect("bridge");

    // 触发优雅关闭信号：立即停止 accept，并通知所有活跃连接发 WS Close 后退出。
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(3), async {
        for (name, ws) in [
            ("hub_ctrl", &mut hub_ctrl),
            ("link", &mut link_ws),
            ("bridge", &mut bridge_ws),
        ] {
            let got = ws.next().await;
            assert!(
                matches!(got, Some(Ok(Message::Close(_)))),
                "{name} 应收到中继发出的 WebSocket Close 帧，实际: {got:?}"
            );
        }
    })
    .await
    .expect("等待活跃连接收到 WS Close 超时");

    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("中继优雅退出超时")
        .expect("join")
        .expect("serve ok");
    assert!(
        TcpStream::connect(addr).await.is_err(),
        "优雅退出后监听端口必须已关闭"
    );
}

#[tokio::test]
async fn control_channel_rejects_oversized_frame_and_offline_link_releases_slot() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("监听");
    let addr = listener.local_addr().expect("地址");
    let server = tokio::spawn(serve(listener, RelayConfig::default()));

    tokio::time::timeout(Duration::from_secs(4), async {
        // 1. /hub 控制通道超 16 KiB 帧由 control_ws_config 直接拦截断开
        let (mut ctrl, _) = connect_async(format!("ws://{addr}/hub?node_id=hub-limit"))
            .await
            .expect("Hub 注册");
        let _ = ctrl.send(Message::Text("x".repeat(20 * 1024).into())).await;
        assert!(matches!(
            ctrl.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));

        // 2. 目标 Hub 不在线时，/link 失败后立即清理占位并关闭连接，不阻塞后续合法连接
        let (mut orphan, _) = connect_async(format!("ws://{addr}/link?node_id=offline-hub"))
            .await
            .expect("Link 握手");
        assert!(matches!(
            orphan.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));
    })
    .await
    .expect("控制限额与离线清理测试超时");

    server.abort();
}

#[tokio::test]
async fn half_open_health_respects_concurrency_limit_and_exits_fast_on_shutdown() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("监听");
    let addr = listener.local_addr().expect("地址");
    let limits = PreHandshakeLimits {
        request_line: 2,
        hub: 2,
        link: 2,
    };
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(serve_inner(
        listener,
        RelayConfig::default(),
        ClientIpHeader::Peer,
        limits,
        async move {
            let _ = shutdown_rx.await;
        },
    ));

    // 两条半截 /health 请求（不发 \r\n\r\n）应继续持有 req_line_permit（上限 2），
    // 在 200ms 紧凑排空预算内并发超限连接被立即拒接，绝不放任无界并发。
    let mut stalled = Vec::new();
    for _ in 0..2 {
        let mut s = TcpStream::connect(addr).await.expect("connect half health");
        s.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .expect("write half health");
        stalled.push(s);
    }
    let mut rejected_by_limit = false;
    let deadline = Instant::now() + Duration::from_millis(180);
    while Instant::now() < deadline {
        let mut probe = TcpStream::connect(addr).await.expect("probe health");
        let _ = probe
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;
        let mut resp = Vec::new();
        let _ = tokio::time::timeout(Duration::from_millis(80), probe.read_to_end(&mut resp)).await;
        if resp.starts_with(b"HTTP/1.1 503") {
            rejected_by_limit = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        rejected_by_limit,
        "半截 /health 必须受 request_line 并发上限约束"
    );
    drop(stalled);

    // 重新发起两条半截 /health，随即触发优雅停机：必须在紧凑时间内退出，不得被 5s 握手超时拖慢。
    let mut stalled2 = Vec::new();
    for _ in 0..2 {
        let mut s = TcpStream::connect(addr)
            .await
            .expect("connect half health 2");
        s.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .expect("write half health 2");
        stalled2.push(s);
    }
    let started = Instant::now();
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_millis(500), server)
        .await
        .expect("半截 /health 存在时优雅停机不得拖慢")
        .expect("join")
        .expect("serve ok");
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "优雅停机耗时过长: {:?}",
        started.elapsed()
    );
    drop(stalled2);
}
