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
async fn per_conn_tab_keys_isolate_streams_and_deny_cross_session_hijack() {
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

    // conn1 附着 s1 并认领 t-1；conn2 同会话附着同名 tab_id 按 (conn_id, tab_id) 独立隔离，互不抢占覆盖。
    mgr.cdp_attach(conn1, "s1", "s1", "tab-1", &ws_url, vp)
        .await
        .expect("attach 1");
    mgr.cdp_attach(conn2, "s1", "s1", "tab-1", &ws_url, vp)
        .await
        .expect("attach 2 isolated by conn_id");
    // 跨会话 s2 尝试附着归属 s1 的标签必须被拒绝。
    assert!(
        mgr.cdp_attach(conn2, "s2", "s2", "tab-x", &ws_url, vp)
            .await
            .is_err()
    );

    // 旧连接断开只回收 conn1 自己的流，不得影响 conn2 的流。
    mgr.detach_for_conn(conn1).await;
    assert!(mgr.cdp_resize_owned(conn1, "tab-1", vp).await.is_err());
    assert!(mgr.cdp_resize_owned(conn2, "tab-1", vp).await.is_ok());

    // 归属校验：仅允许持有该标签的连接与会话操作。
    assert!(mgr.verify_attached_tab(conn2, "tab-1", "s1").await.is_ok());
    assert!(mgr.verify_attached_tab(conn2, "tab-1", "s2").await.is_err());

    mgr.detach_for_conn(conn2).await;
    assert!(mgr.cdp_resize_owned(conn2, "tab-1", vp).await.is_err());

    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cdp_proxy_enforces_isolation_human_lock_url_filter_and_bounds() {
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
    mgr.record_ai_tab_owner("t-lock", "sess-a");
    mgr.set_control("sess-a", WebControlHolder::Human);

    // 1) 跨会话直连他会话页面 WS 必须在握手阶段被 403 拒绝。
    let cross_page = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/{tok_b}/devtools/page/t-lock"
    ))
    .await;
    assert!(cross_page.is_err(), "跨会话不得直连他会话 devtools/page");

    let (mut ws_a, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/{tok_a}/devtools/page/t-lock"
    ))
    .await
    .expect("ws a");

    // 2) 页面级 WS 即使伪造 params.targetId 也无法绕过本页人机锁。
    ws_a.send(Message::Text(
        json!({
            "id": 1,
            "method": "Runtime.evaluate",
            "params": {"expression": "1+1", "targetId": "fake-unlocked"}
        })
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

    // 3) 人机锁期间移除的高敏方法 Page.captureScreenshot 亦被拦截，严格只读 DOM.getDocument 放行。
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
    assert_eq!(v2["error"]["data"]["reason"], "human_control_locked");

    ws_a.send(Message::Text(
        json!({"id": 20, "method": "DOM.getDocument", "params": {}})
            .to_string()
            .into(),
    ))
    .await
    .expect("send dom");
    let r20 = tokio::time::timeout(Duration::from_secs(2), ws_a.next())
        .await
        .expect("timeout")
        .expect("msg")
        .expect("ok");
    let v20: serde_json::Value =
        serde_json::from_str(&r20.into_text().expect("txt")).expect("json");
    assert!(
        v20.get("result").is_some(),
        "只读 DOM.getDocument 应放行: {v20}"
    );

    // 4) 浏览器级 WS：未知 sessionId fail-closed、跨会话 Target.attachToTarget 被拒、全局写域锁期被拒、非 http(s) URL 被拒。
    let (mut ws_b, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/{tok_b}/devtools/browser/b1"
    ))
    .await
    .expect("ws b browser");
    for (id, payload, expected_reason) in [
        (
            3,
            json!({"id": 3, "sessionId": "ghost-sid", "method": "Runtime.evaluate", "params": {}}),
            "unauthorized_cdp_session",
        ),
        (
            4,
            json!({"id": 4, "method": "Target.attachToTarget", "params": {"targetId": "t-lock"}}),
            "cross_session_denied",
        ),
        (
            5,
            json!({"id": 5, "method": "Browser.close", "params": {}}),
            "human_control_locked",
        ),
        (
            6,
            json!({"id": 6, "method": "Target.createTarget", "params": {"url": "file:///etc/passwd"}}),
            "human_control_locked",
        ),
    ] {
        ws_b.send(Message::Text(payload.to_string().into()))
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
            val["error"]["data"]["reason"], expected_reason,
            "case {id} got {val}"
        );
    }

    // 释放人机锁后，代理层仍必须拦截 file:/// 与 javascript: 导航及开页。
    mgr.set_control("sess-a", WebControlHolder::Ai);
    ws_a.send(Message::Text(
        json!({"id": 7, "method": "Page.navigate", "params": {"url": "file:///etc/passwd"}})
            .to_string()
            .into(),
    ))
    .await
    .expect("send nav");
    let r7 = tokio::time::timeout(Duration::from_secs(2), ws_a.next())
        .await
        .expect("timeout")
        .expect("msg")
        .expect("ok");
    let v7: serde_json::Value = serde_json::from_str(&r7.into_text().expect("txt")).expect("json");
    assert_eq!(v7["error"]["data"]["reason"], "invalid_navigate_url");

    ws_b.send(Message::Text(
        json!({"id": 8, "method": "Target.createTarget", "params": {"url": "chrome://settings"}})
            .to_string()
            .into(),
    ))
    .await
    .expect("send create");
    let r8 = tokio::time::timeout(Duration::from_secs(2), ws_b.next())
        .await
        .expect("timeout")
        .expect("msg")
        .expect("ok");
    let v8: serde_json::Value = serde_json::from_str(&r8.into_text().expect("txt")).expect("json");
    assert_eq!(v8["error"]["data"]["reason"], "invalid_navigate_url");

    // 5) 错误的 devtools/browser/<id> 路径必须被拒绝。
    let bad_browser = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/{tok_b}/devtools/browser/other-instance"
    ))
    .await;
    assert!(bad_browser.is_err());

    // 6) revoke_owner 必须即时踢断活跃 WS 连接。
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
    mgr.record_ai_tab_owner("t-p1", "root-1");

    let proxy = WebCdpProxy::start(mgr.clone()).await.expect("start proxy");
    let ep = proxy.endpoint_for_owner("root-1");
    let ep_other = proxy.endpoint_for_owner("root-2");
    let parsed: tokio_tungstenite::tungstenite::http::Uri = ep.parse().expect("uri");
    let parsed_other: tokio_tungstenite::tungstenite::http::Uri = ep_other.parse().expect("uri2");
    let proxy_port = parsed.port_u16().expect("port");
    let token = parsed.path().trim_matches('/');
    let token_other = parsed_other.path().trim_matches('/');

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

    // 合法令牌仅返回归属本会话的页面清单，绝不泄露真实 Chrome 端口或他会话页面。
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

    // 另一会话的 /json/list 必须过滤掉不属于自己的 t-p1。
    let mut other = TcpStream::connect(("127.0.0.1", proxy_port))
        .await
        .expect("connect");
    let other_req = format!("GET /{token_other}/json/list HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    other.write_all(other_req.as_bytes()).await.expect("write");
    let mut other_resp = String::new();
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        other.read_to_string(&mut other_resp),
    )
    .await;
    assert!(other_resp.starts_with("HTTP/1.1 200"), "got: {other_resp}");
    assert!(
        !other_resp.contains("t-p1"),
        "他会话不应看到 t-p1: {other_resp}"
    );

    // mcp_for_owner 不得将 bearer token 放进 args，而应写入 0600 文件并通过环境变量传递。
    let mcp = proxy.mcp_for_owner("root-1", &dir).expect("mcp_for_owner");
    assert!(
        mcp.args.iter().all(|a| !a.contains(token)),
        "args 不得泄露明文令牌: {:?}",
        mcp.args
    );
    assert!(
        mcp.env
            .iter()
            .any(|(k, v)| k == "MESH_BROWSER_CDP_TOKEN_FILE" && std::path::Path::new(v).is_file())
    );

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

    proxy.cleanup_all_tokens();
    proxy.shutdown_handle().notify_waiters();
    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}
