//! 中继核心单元回归测试：验证 Bearer 鉴权、拒绝 query 口令与双向密文桥接。

use super::*;
use tokio_tungstenite::connect_async;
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
    let control = handle_hub(ws, "hub-fail".into(), Arc::clone(&state));
    tokio::pin!(control);
    assert!(futures_util::poll!(&mut control).is_pending());
    let tx = state.hubs.lock().await["hub-fail"].tx.clone();
    tx.try_send("通知".into()).expect("投递通知");
    tokio::time::timeout(Duration::from_secs(1), control)
        .await
        .expect("即时写错未退出控制循环")
        .expect("控制循环收尾");
    assert!(!state.hubs.lock().await.contains_key("hub-fail"));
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
    let first = handle_hub(old, "重复节点".into(), Arc::clone(&state));
    tokio::pin!(first);
    assert!(futures_util::poll!(&mut first).is_pending());
    // 故意保留旧发送端，且让写入卡在满管道上。仅依赖 rx.recv() 返回 None 无法退出。
    let old_tx = state.hubs.lock().await["重复节点"].tx.clone();
    old_tx.try_send("a".repeat(128)).expect("通知旧 Hub");
    assert!(futures_util::poll!(&mut first).is_pending());
    assert_eq!(old_tx.capacity(), HUB_NOTICE_QUEUE);
    let second = handle_hub(new, "重复节点".into(), Arc::clone(&state));
    tokio::pin!(second);
    assert!(futures_util::poll!(&mut second).is_pending());
    tokio::time::timeout(Duration::from_secs(1), first)
        .await
        .expect("旧控制任务未被中止")
        .expect("旧控制任务退出");
    assert!(old_tx.is_closed());
    assert!(!state.hubs.lock().await["重复节点"].tx.is_closed());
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
