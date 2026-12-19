//! 浏览器级 WS 危险/透传方法拦截、`Target.*` 上游事件过滤与禁用盲认领回归测试。

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;

use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_browser::ManagedBrowser;
use crate::workspace::web_proxy::WebCdpProxy;

#[tokio::test]
async fn browser_ws_blocks_passthrough_methods_and_filters_target_events() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let child = tokio::process::Command::new("sleep")
        .arg("60")
        .kill_on_drop(true)
        .spawn()
        .expect("spawn");
    let browser = ManagedBrowser::for_test(port, false, child);

    // 模拟上游浏览器：对 Target.getTargets 返回多会话标签；收到 Target.createTarget 时先发未归属标签事件再返回真实 targetId。
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut peek = [0u8; 512];
                let n = socket.peek(&mut peek).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&peek[..n]).into_owned();
                if head.to_ascii_lowercase().contains("upgrade: websocket") {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(socket).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                        let id = v.get("id").cloned().unwrap_or(json!(0));
                        match v.get("method").and_then(|m| m.as_str()) {
                            Some("Target.getTargets") => {
                                let _ = ws
                                    .send(Message::Text(
                                        json!({
                                            "id": id,
                                            "result": {
                                                "targetInfos": [
                                                    {"targetId": "t-a", "type": "page", "url": "https://a.example"},
                                                    {"targetId": "t-b", "type": "page", "url": "https://b.example"}
                                                ]
                                            }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            }
                            Some("Target.createTarget") => {
                                for ev in [
                                    json!({"method": "Target.targetCreated", "params": {"targetInfo": {"targetId": "t-b"}}}),
                                    json!({"method": "Target.targetInfoChanged", "params": {"targetInfo": {"targetId": "t-b"}}}),
                                    json!({"method": "Target.attachedToTarget", "params": {"sessionId": "sid-b", "targetInfo": {"targetId": "t-b"}}}),
                                    json!({"method": "Target.attachedToTarget", "params": {"sessionId": "sid-unowned", "targetInfo": {"targetId": "t-user"}}}),
                                    json!({"method": "Target.targetDestroyed", "params": {"targetId": "t-b"}}),
                                    json!({"method": "Target.targetCreated", "params": {"targetInfo": {"targetId": "t-a"}}}),
                                    json!({"id": id, "result": {"targetId": "t-new"}}),
                                ] {
                                    let _ = ws.send(Message::Text(ev.to_string().into())).await;
                                }
                            }
                            _ => {
                                let _ = ws
                                    .send(Message::Text(
                                        json!({"id": id, "result": {}}).to_string().into(),
                                    ))
                                    .await;
                            }
                        }
                    }
                    return;
                }
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let first = head.lines().next().unwrap_or("");
                let body = if first.contains("/json/version") {
                    json!({
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/b-iso")
                    })
                    .to_string()
                } else {
                    json!([
                        {
                            "id": "t-a",
                            "type": "page",
                            "title": "A",
                            "url": "https://a.example",
                            "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t-a")
                        },
                        {
                            "id": "t-b",
                            "type": "page",
                            "title": "B",
                            "url": "https://b.example",
                            "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t-b")
                        }
                    ])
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

    let dir = std::env::temp_dir().join(format!("mesh-web-iso-{}", uuid::Uuid::new_v4()));
    let (tx, _) = broadcast::channel(16);
    let mgr = WebPreviewManager::new(dir.clone(), tx);
    mgr.attach_managed_for_test(browser).await;
    mgr.record_ai_tab_owner("t-a", "sess-a");
    mgr.record_ai_tab_owner("t-b", "sess-b");

    let proxy = WebCdpProxy::start(mgr.clone()).await.expect("start proxy");
    let ep_a = proxy.endpoint_for_owner("sess-a");
    let parsed: tokio_tungstenite::tungstenite::http::Uri = ep_a.parse().expect("uri");
    let pport = parsed.port_u16().expect("port");
    let tok_a = parsed.path().trim_matches('/');
    // 先访问 /json/version 登记 current_browser_ws_path，模拟真实客户端建立浏览器级 WS 的完整流程。
    let mut ver_sock = tokio::net::TcpStream::connect(("127.0.0.1", pport))
        .await
        .expect("connect ver");
    ver_sock
        .write_all(
            format!("GET /{tok_a}/json/version HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes(),
        )
        .await
        .expect("write ver");
    let mut ver_resp = String::new();
    ver_sock
        .read_to_string(&mut ver_resp)
        .await
        .expect("read ver");
    assert!(ver_resp.starts_with("HTTP/1.1 200"), "ver_resp: {ver_resp}");

    let (mut ws_a, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{pport}/{tok_a}/devtools/browser/b-iso"
    ))
    .await
    .expect("ws a");

    // 1. 危险/透传方法（含未上锁时的 Browser.close）必须全部被代理直接拒绝。
    for (id, method, params) in [
        (
            1,
            "Target.sendMessageToTarget",
            json!({"sessionId": "sid-b", "message": "{}"}),
        ),
        (
            2,
            "Target.setAutoAttach",
            json!({"autoAttach": true, "flatten": false}),
        ),
        (
            3,
            "Target.disposeBrowserContext",
            json!({"browserContextId": "bc-1"}),
        ),
        (
            4,
            "Browser.setDownloadBehavior",
            json!({"behavior": "allow"}),
        ),
        (5, "Browser.close", json!({})),
    ] {
        ws_a.send(Message::Text(
            json!({"id": id, "method": method, "params": params})
                .to_string()
                .into(),
        ))
        .await
        .expect("send");
        let resp = tokio::time::timeout(Duration::from_secs(2), ws_a.next())
            .await
            .expect("timeout")
            .expect("msg")
            .expect("ok");
        let val: serde_json::Value =
            serde_json::from_str(&resp.into_text().expect("txt")).expect("json");
        assert_eq!(
            val["error"]["data"]["reason"], "browser_method_denied",
            "{method}: {val}"
        );
    }

    // 2. Target.getTargets 响应必须仅保留本会话拥有的标签。
    ws_a.send(Message::Text(
        json!({"id": 10, "method": "Target.getTargets", "params": {}})
            .to_string()
            .into(),
    ))
    .await
    .expect("send getTargets");
    let r10 = tokio::time::timeout(Duration::from_secs(2), ws_a.next())
        .await
        .expect("timeout")
        .expect("msg")
        .expect("ok");
    let v10: serde_json::Value =
        serde_json::from_str(&r10.into_text().expect("txt")).expect("json");
    let infos = v10["result"]["targetInfos"]
        .as_array()
        .expect("targetInfos");
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0]["targetId"], "t-a");

    // 3. Target.createTarget 期间必须过滤他会话事件，且绝不盲认领未归属标签 t-user。
    ws_a.send(Message::Text(
        json!({"id": "c-1", "method": "Target.createTarget", "params": {"url": "https://example.com"}})
            .to_string()
            .into(),
    ))
    .await
    .expect("send create");
    let ev1 = tokio::time::timeout(Duration::from_secs(2), ws_a.next())
        .await
        .expect("timeout")
        .expect("msg")
        .expect("ok");
    let v_ev1: serde_json::Value =
        serde_json::from_str(&ev1.into_text().expect("txt")).expect("json");
    assert_eq!(v_ev1["method"], "Target.targetCreated", "v_ev1: {v_ev1}");
    assert_eq!(
        v_ev1["params"]["targetInfo"]["targetId"], "t-a",
        "v_ev1: {v_ev1}"
    );

    let ev2 = tokio::time::timeout(Duration::from_secs(2), ws_a.next())
        .await
        .expect("timeout")
        .expect("msg")
        .expect("ok");
    let v_ev2: serde_json::Value =
        serde_json::from_str(&ev2.into_text().expect("txt")).expect("json");
    assert_eq!(v_ev2["id"], "c-1");
    assert_eq!(v_ev2["result"]["targetId"], "t-new");
    assert!(mgr.is_target_strictly_owned_by("t-new", "sess-a"));
    assert!(!mgr.is_target_strictly_owned_by("t-user", "sess-a"));

    proxy.cleanup_all_tokens();
    proxy.shutdown_handle().notify_waiters();
    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}
