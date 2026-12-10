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
