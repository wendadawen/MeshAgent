//! CDP 附着竞态安全、连接回收与透明代理令牌鉴权单元测试。

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, oneshot};
use tokio_tungstenite::tungstenite::Message;

use super::WebPreviewManager;
use crate::workspace::CdpControl;
use crate::workspace::web_browser::ManagedBrowser;
use crate::workspace::web_cdp::CdpViewport;
use crate::workspace::web_proxy::WebCdpProxy;
use crate::workspace::web_test_support::{mock_cdp_server, write_json};

async fn http_get_text(port: u16, path: &str) -> String {
    let mut sock = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    sock.write_all(req.as_bytes()).await.expect("write");
    let mut resp = String::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), sock.read_to_string(&mut resp)).await;
    resp
}

async fn recv_ws_json(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> serde_json::Value {
    let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .expect("timeout")
        .expect("msg")
        .expect("ok");
    serde_json::from_str(&msg.into_text().expect("txt")).expect("json")
}

async fn mock_cdp_port(
    page_id: &str,
) -> (
    ManagedBrowser,
    u16,
    tokio::sync::mpsc::UnboundedReceiver<()>,
) {
    let (ws_tx, ws_rx) = tokio::sync::mpsc::unbounded_channel();
    let pid = page_id.to_owned();
    let (browser, port) = mock_cdp_server(
        move |mut ws, _port| {
            let ws_tx = ws_tx.clone();
            async move {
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
            }
        },
        move |mut socket, first, port| {
            let pid = pid.clone();
            async move {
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
                write_json(&mut socket, &body).await;
            }
        },
    )
    .await;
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

    // 未登记归属的标签不得被任意会话直接附着抢占。
    assert!(
        mgr.cdp_attach(conn1, "s1", "s1", "tab-unowned", &ws_url, vp)
            .await
            .is_err()
    );

    // 登记 t-1 归属 s1 后，conn1/conn2 同会话附着同名 tab_id 按 (conn_id, tab_id) 独立隔离，互不抢占覆盖。
    mgr.record_ai_tab_owner("t-1", "s1");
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
    assert!(
        mgr.cdp_control(conn1, "tab-1", None, CdpControl::Resize(vp))
            .await
            .is_err()
    );
    assert!(
        mgr.cdp_control(conn2, "tab-1", None, CdpControl::Resize(vp))
            .await
            .is_ok()
    );

    // 归属校验：仅允许持有该标签的连接与会话操作。
    assert!(mgr.verify_attached_tab(conn2, "tab-1", "s1").await.is_ok());
    assert!(mgr.verify_attached_tab(conn2, "tab-1", "s2").await.is_err());

    mgr.detach_for_conn(conn2).await;
    assert!(
        mgr.cdp_control(conn2, "tab-1", None, CdpControl::Resize(vp))
            .await
            .is_err()
    );

    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cdp_proxy_enforces_isolation_url_filter_and_bounds() {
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

    // 登记 t-lock 归属 sess-a。
    mgr.record_ai_tab_owner("t-lock", "sess-a");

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

    // 2) 自有页面 WS 可正常调用 DOM.getDocument。
    ws_a.send(Message::Text(
        json!({"id": 20, "method": "DOM.getDocument", "params": {}})
            .to_string()
            .into(),
    ))
    .await
    .expect("send dom");
    let v20 = recv_ws_json(&mut ws_a).await;
    assert!(v20.get("result").is_some(), "DOM.getDocument 应放行: {v20}");

    // 3) 浏览器级 WS：未知 sessionId fail-closed、跨会话 Target.attachToTarget 被拒、全局危险方法 Browser.close 被拒、非 http(s) URL 被拒。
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
            "browser_method_denied",
        ),
        (
            6,
            json!({"id": 6, "method": "Target.createTarget", "params": {"url": "javascript:alert(1)"}}),
            "invalid_navigate_url",
        ),
    ] {
        ws_b.send(Message::Text(payload.to_string().into()))
            .await
            .expect("send b");
        let val = recv_ws_json(&mut ws_b).await;
        assert_eq!(
            val["error"]["data"]["reason"], expected_reason,
            "case {id} got {val}"
        );
    }

    // 代理层彻底禁绝 file:// 与 chrome:// 等非 http(s) 协议。
    for (id, payload) in [
        (
            7,
            json!({"id": 7, "method": "Page.navigate", "params": {"url": "file:///Users/demo/page.html"}}),
        ),
        (
            8,
            json!({"id": 8, "method": "Target.createTarget", "params": {"url": "chrome://settings"}}),
        ),
    ] {
        let ws = if id == 7 { &mut ws_a } else { &mut ws_b };
        ws.send(Message::Text(payload.to_string().into()))
            .await
            .expect("send denied url");
        let v = recv_ws_json(ws).await;
        assert_eq!(
            v["error"]["data"]["reason"], "invalid_navigate_url",
            "case {id}: {v}"
        );
    }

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

    // 7) revoke_all（关闭 browser_mcp_enabled 时调用）必须即时踢断所有剩余会话的活跃 WS 连接并吊销令牌。
    proxy.revoke_all();
    let closed_b = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(item) = ws_b.next().await {
            if matches!(item, Ok(Message::Close(_)) | Err(_)) {
                return true;
            }
        }
        true
    })
    .await
    .expect("revoke_all 必须即时断开所有活跃代理 WS");
    assert!(closed_b);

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
    let resp = http_get_text(proxy_port, "/wrong-token/json/list").await;
    assert!(resp.starts_with("HTTP/1.1 403"), "got: {resp}");

    // 合法令牌仅返回归属本会话的页面清单，绝不泄露真实 Chrome 端口或他会话页面。
    let list_path = format!("/{token}/json/list");
    let ok_resp = http_get_text(proxy_port, &list_path).await;
    assert!(ok_resp.starts_with("HTTP/1.1 200"), "got: {ok_resp}");
    assert!(ok_resp.contains(&format!(
        "ws://127.0.0.1:{proxy_port}/{token}/devtools/page/t-p1"
    )));

    // 另一会话的 /json/list 必须过滤掉不属于自己的 t-p1。
    let other_resp = http_get_text(proxy_port, &format!("/{token_other}/json/list")).await;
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
    assert!(
        mcp.env
            .iter()
            .any(|(k, v)| k == "MESH_BROWSER_OWNER_ID" && v == "root-1")
    );

    // 吊销令牌后立即可拒绝。
    proxy.revoke_owner("root-1");
    let rev_resp = http_get_text(proxy_port, &list_path).await;
    assert!(rev_resp.starts_with("HTTP/1.1 403"), "got: {rev_resp}");

    proxy.cleanup_all_tokens();
    proxy.shutdown_handle().notify_waiters();
    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cdp_close_tab_checks_ws_success_and_request_close_is_bounded() {
    use crate::workspace::web_browser::{cdp_close_tab, request_browser_close};

    // 1) HTTP /json/close 返回 500 时回落 WS Target.closeTarget，严格校验 result.success。
    let (mut browser, port) = mock_cdp_server(
        move |mut ws, _port| async move {
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                if v.get("method").and_then(|x| x.as_str()) == Some("Browser.close") {
                    // 故意保持连接打开且不回复关闭握手，验证 request_browser_close 发完即返不苦等。
                    std::future::pending::<()>().await;
                }
                let id = v.get("id").and_then(|x| x.as_u64()).unwrap_or(1);
                let tid = v
                    .pointer("/params/targetId")
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                let ok = tid == "t-ok";
                let _ = ws
                    .send(Message::Text(
                        json!({"id": id, "result": {"success": ok}})
                            .to_string()
                            .into(),
                    ))
                    .await;
            }
        },
        move |mut socket, first, port| async move {
            if first.contains("/json/version") {
                let body = json!({
                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/b-close")
                })
                .to_string();
                write_json(&mut socket, &body).await;
            } else {
                let _ = socket
                    .write_all(b"HTTP/1.1 500 Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        },
    )
    .await;

    assert!(cdp_close_tab(port, "t-fail").await.is_err());
    assert!(cdp_close_tab(port, "t-ok").await.is_ok());

    // 2) request_browser_close 收到不回复 WS Close 握手的服务器也必须立刻返回（远小于旧 30s 超时）。
    let started = tokio::time::Instant::now();
    request_browser_close(port).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    browser.shutdown().await;
}

#[tokio::test]
async fn evict_tabs_notifies_evicted_owner_and_stuck_close_preserves_ledger() {
    let dir = std::env::temp_dir().join(format!("mesh-web-evict-{}", uuid::Uuid::new_v4()));
    let (tx, mut rx) = broadcast::channel(32);
    let mgr = WebPreviewManager::new(dir.clone(), tx);
    let pages = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let pages_http = std::sync::Arc::clone(&pages);
    let (browser, port) = mock_cdp_server(
        move |mut ws, _port| async move {
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                let id = v.get("id").and_then(|x| x.as_u64()).unwrap_or(1);
                let _ = ws
                    .send(Message::Text(json!({"id": id, "result": {}}).to_string().into()))
                    .await;
            }
        },
        move |mut socket, first, port| {
            let pages_conn = std::sync::Arc::clone(&pages_http);
            async move {
                if first.contains("/json/version") {
                    let body = json!({
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/b-ev")
                    })
                    .to_string();
                    write_json(&mut socket, &body).await;
                } else if first.contains("/json/list") {
                    let body = serde_json::Value::Array(pages_conn.lock().await.clone()).to_string();
                    write_json(&mut socket, &body).await;
                } else if let Some(tid) = first
                    .split_whitespace()
                    .nth(1)
                    .and_then(|p| p.strip_prefix("/json/close/"))
                {
                    // t-stuck 模拟 beforeunload 拦截关页：HTTP 返回 200 但仍留在 /json/list。
                    if tid != "t-stuck" {
                        pages_conn
                            .lock()
                            .await
                            .retain(|p| p.get("id").and_then(|x| x.as_str()) != Some(tid));
                    }
                    write_json(&mut socket, "\"Target is closing\"").await;
                }
            }
        },
    )
    .await;
    {
        let mut list = pages.lock().await;
        for i in 0..crate::workspace::web_control::MAX_TABS_PER_SESSION {
            let id = format!("t-{i}");
            list.push(json!({
                "id": id,
                "type": "page",
                "title": id,
                "url": "https://example.com",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t-{i}")
            }));
        }
        list.push(json!({
            "id": "t-stuck",
            "type": "page",
            "title": "Stuck",
            "url": "https://stuck.example",
            "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t-stuck")
        }));
    }
    mgr.attach_managed_for_test(browser).await;
    mgr.ensure_browser().await.expect("ensure");
    for i in 0..crate::workspace::web_control::MAX_TABS_PER_SESSION {
        mgr.record_ai_tab_owner(&format!("t-{i}"), "sess-ev");
    }
    mgr.record_ai_tab_owner("t-stuck", "sess-stuck");
    while rx.try_recv().is_ok() {}

    // 1) 触发配额驱逐后，被驱逐页所属会话必须收到 WebTargetsChanged。
    mgr.enforce_ai_tab_quota("sess-ev").await;
    let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("evict notify timeout")
        .expect("recv");
    assert!(matches!(
        ev.event,
        mesh_protocol::Event::WebTargetsChanged { ref owner_id, active_target_id: None }
            if owner_id == "sess-ev"
    ));

    // 2) 页面未实际从 /json/list 消失时，cdp_close_tab_for_owner 报错且保留归属账本。
    assert!(
        mgr.cdp_close_tab_for_owner(port, "t-stuck", "sess-stuck")
            .await
            .is_err()
    );
    assert!(mgr.is_target_strictly_owned_by("t-stuck", "sess-stuck"));

    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cancelled_cdp_attach_releases_stream_lease_and_unprotects_target() {
    let dir = std::env::temp_dir().join(format!("mesh-web-cancel-{}", uuid::Uuid::new_v4()));
    let (tx, _) = broadcast::channel(8);
    let mgr = WebPreviewManager::new(dir.clone(), tx);

    // 绑定一个只接受 TCP 连接但不回复 WS 握手的端口，模拟 cdp_attach 在握手中途被取消。
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (accepted_tx, accepted_rx) = oneshot::channel();
    let stall_srv = tokio::spawn(async move {
        if let Ok((_sock, _)) = listener.accept().await {
            let _ = accepted_tx.send(());
            std::future::pending::<()>().await;
        }
    });

    mgr.last_port
        .store(port, std::sync::atomic::Ordering::Relaxed);
    mgr.record_ai_tab_owner("t-cancel", "s1");
    let ws_url = format!("ws://127.0.0.1:{port}/devtools/page/t-cancel");
    let vp = CdpViewport::from_request(800, 600, Some(2), Some(false));
    let conn = uuid::Uuid::new_v4();

    let attach_task = tokio::spawn({
        let mgr = mgr.clone();
        async move {
            let _ = mgr.cdp_attach(conn, "s1", "s1", "tab-c", &ws_url, vp).await;
        }
    });
    tokio::time::timeout(Duration::from_secs(2), accepted_rx)
        .await
        .expect("accept timeout")
        .expect("accepted");
    attach_task.abort();
    let _ = attach_task.await;

    assert!(
        crate::util::lock_unpoisoned(&mgr.target_streams).is_empty(),
        "cdp_attach 取消后必须立即释放 TargetStreamLease"
    );
    assert!(
        !mgr.protected_target_ids().await.contains("t-cancel"),
        "已取消的 PendingAttach 不得继续保护目标标签"
    );

    stall_srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
