//! CDP 附着竞态安全、连接回收与透明代理令牌鉴权单元测试。

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, oneshot};
use tokio_tungstenite::tungstenite::Message;

use super::WebPreviewManager;
use crate::workspace::web_browser::ManagedBrowser;
use crate::workspace::web_cdp::CdpViewport;
use crate::workspace::web_proxy::WebCdpProxy;

async fn mock_cdp_port(
    page_id: &str,
) -> (
    ManagedBrowser,
    u16,
    tokio::sync::mpsc::UnboundedReceiver<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (ws_tx, ws_rx) = tokio::sync::mpsc::unbounded_channel();
    let pid = page_id.to_owned();
    let child = tokio::process::Command::new("sleep")
        .arg("60")
        .kill_on_drop(true)
        .spawn()
        .expect("spawn");
    let browser = ManagedBrowser::for_test(port, false, child);

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let pid = pid.clone();
            let ws_tx = ws_tx.clone();
            tokio::spawn(async move {
                let mut peek = [0u8; 512];
                let n = socket.peek(&mut peek).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&peek[..n]).into_owned();
                if head.to_ascii_lowercase().contains("upgrade: websocket") {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(socket).await else {
                        return;
                    };
                    let _ = ws_tx.send(());
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                        let id = v.get("id").and_then(|x| x.as_u64()).unwrap_or(1);
                        let _ = ws
                            .send(Message::Text(
                                json!({"id": id, "result": {}}).to_string().into(),
                            ))
                            .await;
                    }
                    return;
                }
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let first = head.lines().next().unwrap_or("");
                let body = if first.contains("/json/version") {
                    json!({"webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/b1")}).to_string()
                } else {
                    json!([{
                        "id": pid,
                        "type": "page",
                        "title": "Test",
                        "url": "https://example.com",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/{pid}")
                    }])
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });
    (browser, port, ws_rx)
}

#[tokio::test]
async fn newest_attach_wins_and_stale_detach_preserves_stream() {
    let dir = std::env::temp_dir().join(format!("mesh-web-res-{}", uuid::Uuid::new_v4()));
    let (tx, _) = broadcast::channel(16);
    let mgr = WebPreviewManager::new(dir.clone(), tx);
    let (browser, port, _ws_rx) = mock_cdp_port("t-1").await;
    mgr.attach_managed_for_test(browser).await;
    mgr.ensure_browser().await.expect("ensure");

    let ws_url = format!("ws://127.0.0.1:{port}/devtools/page/t-1");
    let vp = CdpViewport::from_request(1280, 800, Some(2), Some(false));
    let conn1 = uuid::Uuid::new_v4();
    let conn2 = uuid::Uuid::new_v4();

    mgr.cdp_attach(conn1, "s1", "tab-1", &ws_url, vp)
        .await
        .expect("attach 1");
    mgr.cdp_attach(conn2, "s1", "tab-1", &ws_url, vp)
        .await
        .expect("attach 2 supersedes 1");

    // 旧连接断开只回收旧流，不得误断新连接接管的流。
    mgr.detach_for_conn(conn1).await;
    assert!(mgr.cdp_resize("tab-1", vp).await.is_ok());

    // 归属校验：仅允许持有该标签的连接与会话操作，跨连接/跨会话一律拒绝。
    assert!(mgr.cdp_resize_owned(conn2, "s1", "tab-1", vp).await.is_ok());
    assert!(
        mgr.cdp_resize_owned(conn1, "s1", "tab-1", vp)
            .await
            .is_err()
    );
    assert!(
        mgr.cdp_resize_owned(conn2, "s2", "tab-1", vp)
            .await
            .is_err()
    );

    mgr.detach_for_conn(conn2).await;
    assert!(mgr.cdp_resize("tab-1", vp).await.is_err());

    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cdp_proxy_revokes_active_ws_and_enforces_cross_session_human_lock() {
    use mesh_protocol::WebControlHolder;

    let dir = std::env::temp_dir().join(format!("mesh-web-lockws-{}", uuid::Uuid::new_v4()));
    let (tx, _) = broadcast::channel(16);
    let mgr = WebPreviewManager::new(dir.clone(), tx);
    let (browser, _port, _ws_rx) = mock_cdp_port("t-lock").await;
    mgr.attach_managed_for_test(browser).await;
    mgr.ensure_browser().await.expect("ensure");

    let proxy = WebCdpProxy::start(mgr.clone()).await.expect("start proxy");
    let ep_a = proxy.endpoint_for_owner("sess-a");
    let ep_b = proxy.endpoint_for_owner("sess-b");
    let uri_a: tokio_tungstenite::tungstenite::http::Uri = ep_a.parse().expect("uri a");
    let uri_b: tokio_tungstenite::tungstenite::http::Uri = ep_b.parse().expect("uri b");
    let port = uri_a.port_u16().expect("port");
    let tok_a = uri_a.path().trim_matches('/');
    let tok_b = uri_b.path().trim_matches('/');

    // 登记 t-lock 归属 sess-a，并开启 sess-a 人机锁。
    mgr.record_ai_tab_owner("t-lock", "sess-a").await;
    mgr.set_control("sess-a", WebControlHolder::Human);

    let (mut ws_a, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/{tok_a}/devtools/page/t-lock"
    ))
    .await
    .expect("ws a");
    let (mut ws_b, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/{tok_b}/devtools/page/t-lock"
    ))
    .await
    .expect("ws b");

    // 1) 同会话锁期间拦截 Runtime.evaluate，放行 Page.captureScreenshot。
    ws_a.send(Message::Text(
        json!({"id": 1, "method": "Runtime.evaluate", "params": {"expression": "1+1"}})
            .to_string()
            .into(),
    ))
    .await
    .expect("send eval");
    let r1 = tokio::time::timeout(Duration::from_secs(2), ws_a.next())
        .await
        .expect("timeout")
        .expect("msg")
        .expect("ok");
    let v1: serde_json::Value = serde_json::from_str(&r1.into_text().expect("txt")).expect("json");
    assert_eq!(v1["error"]["data"]["reason"], "human_control_locked");

    ws_a.send(Message::Text(
        json!({"id": 2, "method": "Page.captureScreenshot", "params": {}})
            .to_string()
            .into(),
    ))
    .await
    .expect("send shot");
    let r2 = tokio::time::timeout(Duration::from_secs(2), ws_a.next())
        .await
        .expect("timeout")
        .expect("msg")
        .expect("ok");
    let v2: serde_json::Value = serde_json::from_str(&r2.into_text().expect("txt")).expect("json");
    assert!(v2.get("result").is_some(), "只读截图应放行: {v2}");

    // 2) 跨会话 sess-b 尝试关闭浏览器或写入 sess-a 被锁定的标签均被拦截。
    for (id, method) in [(3, "Browser.close"), (4, "Page.navigate")] {
        ws_b.send(Message::Text(
            json!({"id": id, "method": method, "params": {}})
                .to_string()
                .into(),
        ))
        .await
        .expect("send b");
        let resp = tokio::time::timeout(Duration::from_secs(2), ws_b.next())
            .await
            .expect("timeout")
            .expect("msg")
            .expect("ok");
        let val: serde_json::Value =
            serde_json::from_str(&resp.into_text().expect("txt")).expect("json");
        assert_eq!(
            val["error"]["data"]["reason"], "human_control_locked",
            "跨会话必须拦截 {method}"
        );
    }

    // 3) revoke_owner 必须即时踢断活跃 WS 连接。
    proxy.revoke_owner("sess-a");
    let closed = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(item) = ws_a.next().await {
            if matches!(item, Ok(Message::Close(_)) | Err(_)) {
                return true;
            }
        }
        true
    })
    .await
    .expect("revoke 必须即时断开活跃 WS");
    assert!(closed);

    proxy.shutdown_handle().notify_waiters();
    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cdp_proxy_enforces_token_and_rewrites_loopback_ws_url() {
    let dir = std::env::temp_dir().join(format!("mesh-web-proxy-{}", uuid::Uuid::new_v4()));
    let (tx, _) = broadcast::channel(16);
    let mgr = WebPreviewManager::new(dir.clone(), tx);
    let (browser, _port, _ws_rx) = mock_cdp_port("t-p1").await;
    mgr.attach_managed_for_test(browser).await;

    let proxy = WebCdpProxy::start(mgr.clone()).await.expect("start proxy");
    let ep = proxy.endpoint_for_owner("root-1");
    let parsed: tokio_tungstenite::tungstenite::http::Uri = ep.parse().expect("uri");
    let proxy_port = parsed.port_u16().expect("port");
    let token = parsed.path().trim_matches('/');

    // 非法令牌必须返回 403。
    let mut bad = TcpStream::connect(("127.0.0.1", proxy_port))
        .await
        .expect("connect");
    bad.write_all(b"GET /wrong-token/json/list HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .expect("write");
    let mut resp = String::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), bad.read_to_string(&mut resp)).await;
    assert!(resp.starts_with("HTTP/1.1 403"), "got: {resp}");

    // 合法令牌返回代理重写后的页面清单，绝不泄露真实 Chrome 端口。
    let mut ok = TcpStream::connect(("127.0.0.1", proxy_port))
        .await
        .expect("connect");
    let req = format!("GET /{token}/json/list HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    ok.write_all(req.as_bytes()).await.expect("write");
    let mut ok_resp = String::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), ok.read_to_string(&mut ok_resp)).await;
    assert!(ok_resp.starts_with("HTTP/1.1 200"), "got: {ok_resp}");
    assert!(ok_resp.contains(&format!(
        "ws://127.0.0.1:{proxy_port}/{token}/devtools/page/t-p1"
    )));

    // 吊销令牌后立即可拒绝。
    let (done_tx, done_rx) = oneshot::channel();
    proxy.revoke_owner("root-1");
    let mut revoked = TcpStream::connect(("127.0.0.1", proxy_port))
        .await
        .expect("connect");
    revoked.write_all(req.as_bytes()).await.expect("write");
    let mut rev_resp = String::new();
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        revoked.read_to_string(&mut rev_resp),
    )
    .await;
    let _ = done_tx.send(rev_resp.starts_with("HTTP/1.1 403"));
    assert!(done_rx.await.expect("done"));

    proxy.shutdown_handle().notify_waiters();
    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}
