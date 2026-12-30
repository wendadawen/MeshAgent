//! 浏览器级与页面级 CDP 代理隔离、Playwright 握手兼容、弹窗继承与危险方法封堵回归测试。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;

use crate::workspace::web::WebPreviewManager;
use crate::workspace::web::resilience_tests::{spawn_mock_cdp, write_json};
use crate::workspace::web_proxy::WebCdpProxy;

async fn recv_json(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Value {
    let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .expect("timeout")
        .expect("msg")
        .expect("ok");
    serde_json::from_str(&msg.into_text().expect("txt")).expect("json")
}

async fn send_and_recv(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    payload: Value,
) -> Value {
    ws.send(Message::Text(payload.to_string().into()))
        .await
        .expect("send");
    recv_json(ws).await
}

#[tokio::test]
async fn browser_and_page_ws_enforce_allowlist_playwright_handshake_and_isolation() {
    let upstream_log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let log_srv = Arc::clone(&upstream_log);

    // 模拟上游浏览器（强制校验 Bearer 令牌）：覆盖 Playwright 握手、waitingForDebugger 释放、openerId 弹窗继承与复合 id 响应。
    let chrome_port = spawn_mock_cdp(
        "iso-secret-token",
        move |mut ws, _port| {
            let log_conn = Arc::clone(&log_srv);
            async move {
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let v: Value = serde_json::from_str(&text).unwrap_or_default();
                    log_conn.lock().expect("log").push(v.clone());
                    let id = v.get("id").cloned().unwrap_or(json!(0));
                    match v.get("method").and_then(Value::as_str) {
                        Some("Target.setAutoAttach") => {
                            // 先回复 setAutoAttach，再推送他会话 waitingForDebugger 与自有 openerId 弹窗。
                            for ev in [
                                json!({"id": id, "result": {}}),
                                json!({
                                    "method": "Target.attachedToTarget",
                                    "params": {
                                        "sessionId": "sid-b-wait",
                                        "targetInfo": {"targetId": "t-b", "type": "page"},
                                        "waitingForDebugger": true
                                    }
                                }),
                                json!({
                                    "method": "Target.targetCreated",
                                    "params": {
                                        "targetInfo": {
                                            "targetId": "t-popup",
                                            "type": "page",
                                            "openerId": "t-a"
                                        }
                                    }
                                }),
                                json!({
                                    "method": "Target.attachedToTarget",
                                    "params": {
                                        "sessionId": "sid-popup",
                                        "targetInfo": {
                                            "targetId": "t-popup",
                                            "type": "page",
                                            "openerId": "t-a"
                                        },
                                        "waitingForDebugger": true
                                    }
                                }),
                            ] {
                                let _ = ws.send(Message::Text(ev.to_string().into())).await;
                            }
                        }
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
                        Some("Target.createBrowserContext") => {
                            let _ = ws
                                .send(Message::Text(
                                    json!({"id": id, "result": {"browserContextId": "ctx-a"}})
                                        .to_string()
                                        .into(),
                                ))
                                .await;
                        }
                        Some("Target.getBrowserContexts") => {
                            let _ = ws
                                .send(Message::Text(
                                    json!({"id": id, "result": {"browserContextIds": ["ctx-a", "ctx-b"]}})
                                        .to_string()
                                        .into(),
                                ))
                                .await;
                        }
                        Some("Target.createTarget") => {
                            // 插入同 id 的已附着页内响应，验证复合键不会误删根连接 pending_create_ids。
                            for ev in [
                                json!({"id": id, "sessionId": "sid-popup", "result": {"fromPage": true}}),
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
                            let mut reply = json!({"id": id, "result": {}});
                            if let Some(sid) = v.get("sessionId") {
                                reply["sessionId"] = sid.clone();
                            }
                            let _ = ws.send(Message::Text(reply.to_string().into())).await;
                        }
                    }
                }
            }
        },
        move |mut socket, first, port| async move {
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
            write_json(&mut socket, &body).await;
        },
    )
    .await;

    let dir = std::env::temp_dir().join(format!("mesh-web-iso-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let mgr = WebPreviewManager::new(dir.clone());
    mgr.register_desktop_browser(
        uuid::Uuid::new_v4(),
        chrome_port,
        Some("iso-secret-token".into()),
    )
    .expect("register desktop browser");
    mgr.register_session_target("t-a", "sess-a");
    mgr.register_session_target("t-b", "sess-b");

    let proxy = WebCdpProxy::start(mgr.clone()).await.expect("start proxy");
    let ep_a = proxy.endpoint_for_owner("sess-a");
    let parsed: tokio_tungstenite::tungstenite::http::Uri = ep_a.parse().expect("uri");
    let pport = parsed.port_u16().expect("port");
    let tok_a = parsed.path().trim_matches('/');

    // 先访问 /json/version 登记 current_browser_ws_path。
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

    // 1. Playwright 握手：Target.setAutoAttach(flatten:true) 放行，释放他会话 waitingForDebugger，继承 openerId 弹窗。
    let auto_resp = send_and_recv(
        &mut ws_a,
        json!({
            "id": 100,
            "method": "Target.setAutoAttach",
            "params": {"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}
        }),
    )
    .await;
    assert_eq!(auto_resp["id"], 100);
    let popup_created = recv_json(&mut ws_a).await;
    assert_eq!(popup_created["method"], "Target.targetCreated");
    assert_eq!(popup_created["params"]["targetInfo"]["targetId"], "t-popup");
    let popup_attached = recv_json(&mut ws_a).await;
    assert_eq!(popup_attached["method"], "Target.attachedToTarget");
    assert_eq!(popup_attached["params"]["sessionId"], "sid-popup");
    assert!(mgr.is_target_owned("t-popup", "sess-a"));

    // 2. 先建隔离上下文 ctx-a，再验证省略 browserContextId（默认上下文）与自有 ctx-a 均放行并补齐私有目录，显式空串被拒。
    let ctx_resp = send_and_recv(
        &mut ws_a,
        json!({"id": 11, "method": "Target.createBrowserContext", "params": {}}),
    )
    .await;
    assert_eq!(ctx_resp["result"]["browserContextId"], "ctx-a");

    let dl_blank_ctx = send_and_recv(
        &mut ws_a,
        json!({
            "id": 1001,
            "method": "Browser.setDownloadBehavior",
            "params": {"behavior": "allowAndName", "browserContextId": "   "}
        }),
    )
    .await;
    assert_eq!(
        dl_blank_ctx["error"]["data"]["reason"], "invalid_cdp_message",
        "显式空白 browserContextId 必须被拒: {dl_blank_ctx}"
    );

    // 省略 browserContextId（Playwright connectOverCDP 默认上下文初始化，含临时 downloadPath）
    // 由代理本地返回空确认而不向上游转发，防止劫持默认上下文全局下载目录。
    let dl_default_resp = send_and_recv(
        &mut ws_a,
        json!({
            "id": 1002,
            "method": "Browser.setDownloadBehavior",
            "params": {
                "behavior": "allowAndName",
                "downloadPath": "/tmp/playwright-artifacts-init",
                "eventsEnabled": true
            }
        }),
    )
    .await;
    assert_eq!(
        dl_default_resp,
        json!({"id": 1002, "result": {}}),
        "默认上下文 Browser.setDownloadBehavior 应本地返回安全空确认: {dl_default_resp}"
    );

    let dl_resp = send_and_recv(
        &mut ws_a,
        json!({
            "id": 101,
            "method": "Browser.setDownloadBehavior",
            "params": {"behavior": "allowAndName", "browserContextId": "ctx-a"}
        }),
    )
    .await;
    assert_eq!(dl_resp["id"], 101);
    assert!(dl_resp.get("result").is_some(), "dl_resp: {dl_resp}");

    // 核实上游收到针对 sid-b-wait 的 Runtime.runIfWaitingForDebugger + Target.detachFromTarget、
    // waitForDebuggerOnStart=false 以及按 owner_id 隔离后的下载目录。
    let canonical_out =
        std::fs::canonicalize(dir.join("browser-output")).expect("canonical browser-output");
    let expected_owner_dir = {
        let digest = crate::util::sha256_hex(b"sess-a");
        crate::workspace::external_files::strip_verbatim_prefix(
            &canonical_out.join(&digest[..16]).to_string_lossy(),
        )
    };
    {
        let log = upstream_log.lock().expect("log");
        let auto_fwd = log
            .iter()
            .find(|m| m["method"] == "Target.setAutoAttach")
            .expect("forwarded setAutoAttach");
        assert_eq!(
            auto_fwd["params"]["waitForDebuggerOnStart"], false,
            "BrowserGlobal setAutoAttach 必须强制关闭 waitForDebuggerOnStart: {auto_fwd}"
        );
        assert!(
            log.iter().any(|m| {
                m["method"] == "Runtime.runIfWaitingForDebugger" && m["sessionId"] == "sid-b-wait"
            }),
            "必须释放非本会话 waitingForDebugger: {log:?}"
        );
        assert!(
            log.iter().any(|m| {
                m["method"] == "Target.detachFromTarget" && m["params"]["sessionId"] == "sid-b-wait"
            }),
            "必须解绑非本会话自动附着: {log:?}"
        );
        let dl_fwds: Vec<&Value> = log
            .iter()
            .filter(|m| m["method"] == "Browser.setDownloadBehavior")
            .collect();
        assert_eq!(
            dl_fwds.len(),
            1,
            "仅允许自有隔离上下文下载配置透传，默认上下文绝不可达上游: {dl_fwds:?}"
        );
        assert_eq!(dl_fwds[0]["params"]["browserContextId"], "ctx-a");
        assert_eq!(dl_fwds[0]["params"]["downloadPath"], expected_owner_dir);
    }

    // 3. 浏览器级 WS 实施严格受控白名单；页内常规调试接口（Fetch/Network）须经已附着页会话调用。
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
            4,
            "Target.exposeDevToolsProtocol",
            json!({"targetId": "t-a"}),
        ),
        (5, "Browser.close", json!({})),
        (6, "Browser.crash", json!({})),
        (7, "Browser.crashGpuProcess", json!({})),
        (9, "Fetch.enable", json!({})),
        (12, "Target.attachToBrowserTarget", json!({})),
        (
            13,
            "Network.getCookies",
            json!({"urls": ["https://a.example"]}),
        ),
        (14, "SystemInfo.getProcessInfo", json!({})),
        (15, "Tracing.start", json!({})),
        (16, "Browser.getBrowserCommandLine", json!({})),
    ] {
        let val = send_and_recv(
            &mut ws_a,
            json!({"id": id, "method": method, "params": params}),
        )
        .await;
        assert_eq!(
            val["error"]["data"]["reason"], "browser_method_denied",
            "{method}: {val}"
        );
    }
    for (id, method, params) in [
        (
            8,
            "Storage.getCookies",
            json!({"browserContextId": "ctx-a"}),
        ),
        (
            10,
            "Browser.grantPermissions",
            json!({"permissions": [], "browserContextId": "ctx-a"}),
        ),
    ] {
        let val = send_and_recv(
            &mut ws_a,
            json!({"id": id, "method": method, "params": params}),
        )
        .await;
        assert!(
            val.get("result").is_some(),
            "白名单携带自有上下文应放行 {method}: {val}"
        );
    }
    // 省略 browserContextId（共享默认上下文）放行，显式空串拒绝。
    for (id, method, params) in [
        (801, "Storage.getCookies", json!({})),
        (802, "Browser.grantPermissions", json!({"permissions": []})),
    ] {
        let ok = send_and_recv(
            &mut ws_a,
            json!({"id": id, "method": method, "params": params}),
        )
        .await;
        assert!(
            ok.get("result").is_some(),
            "{method} 默认上下文应放行: {ok}"
        );
    }
    let bad_ctx = send_and_recv(
        &mut ws_a,
        json!({"id": 803, "method": "Storage.getCookies", "params": {"browserContextId": ""}}),
    )
    .await;
    assert_eq!(
        bad_ctx["error"]["data"]["reason"], "invalid_cdp_message",
        "显式空串 browserContextId 必须被拒: {bad_ctx}"
    );
    // flattened 页会话放行 Fetch.enable 与 Network.getCookies。
    for (id, method, params) in [
        (17, "Fetch.enable", json!({})),
        (
            18,
            "Network.getCookies",
            json!({"urls": ["https://a.example"]}),
        ),
    ] {
        let val = send_and_recv(
            &mut ws_a,
            json!({"id": id, "sessionId": "sid-popup", "method": method, "params": params}),
        )
        .await;
        assert!(
            val.get("result").is_some(),
            "页级会话应放行 {method}: {val}"
        );
    }
    // browserContextId 归属隔离：getBrowserContexts 仅返回本会话上下文，跨会话 createTarget/disposeBrowserContext 被拒。
    mgr.record_browser_context_owner("ctx-b", "sess-b");
    let ctxs = send_and_recv(
        &mut ws_a,
        json!({"id": 19, "method": "Target.getBrowserContexts", "params": {}}),
    )
    .await;
    assert_eq!(ctxs["result"]["browserContextIds"], json!(["ctx-a"]));
    for (id, method, params) in [
        (
            21,
            "Target.disposeBrowserContext",
            json!({"browserContextId": "ctx-b"}),
        ),
        (
            22,
            "Target.createTarget",
            json!({"url": "https://example.com", "browserContextId": "ctx-b"}),
        ),
    ] {
        let err = send_and_recv(
            &mut ws_a,
            json!({"id": id, "method": method, "params": params}),
        )
        .await;
        assert_eq!(
            err["error"]["data"]["reason"], "cross_session_denied",
            "{method}: {err}"
        );
    }
    let disposed = send_and_recv(
        &mut ws_a,
        json!({"id": 23, "method": "Target.disposeBrowserContext", "params": {"browserContextId": "ctx-a"}}),
    )
    .await;
    assert!(
        disposed.get("result").is_some(),
        "应允许销毁自有上下文: {disposed}"
    );
    assert!(!mgr.is_browser_context_owned_by("ctx-a", "sess-a"));
    ws_a.send(Message::Text("not-json".into()))
        .await
        .expect("send bad json");
    let bad_json = recv_json(&mut ws_a).await;
    assert_eq!(bad_json["error"]["data"]["reason"], "invalid_cdp_message");

    // 4. Target.getTargets 仅保留本会话拥有的标签。
    let v10 = send_and_recv(
        &mut ws_a,
        json!({"id": 20, "method": "Target.getTargets", "params": {}}),
    )
    .await;
    let infos = v10["result"]["targetInfos"]
        .as_array()
        .expect("targetInfos");
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0]["targetId"], "t-a");

    // 5. Target.createTarget 期间过滤他会话事件，且页内同 id=77 响应不破坏根连接归属登记。
    ws_a.send(Message::Text(
        json!({"id": 77, "method": "Target.createTarget", "params": {"url": "https://example.com"}})
            .to_string()
            .into(),
    ))
    .await
    .expect("send create");
    let v_page_resp = recv_json(&mut ws_a).await;
    assert_eq!(v_page_resp["sessionId"], "sid-popup");
    let v_ev1 = recv_json(&mut ws_a).await;
    assert_eq!(v_ev1["method"], "Target.targetCreated", "v_ev1: {v_ev1}");
    assert_eq!(v_ev1["params"]["targetInfo"]["targetId"], "t-a");
    let v_ev2 = recv_json(&mut ws_a).await;
    assert_eq!(v_ev2["id"], 77);
    assert_eq!(v_ev2["result"]["targetId"], "t-new");
    assert!(mgr.is_target_owned("t-new", "sess-a"));
    assert!(!mgr.is_target_owned("t-user", "sess-a"));

    // 6. 页面级 WS (/devtools/page/t-a) 阻断 Target.*/Browser.* 短路与 sessionId 多路复用，放行常规调试接口。
    let (mut ws_page, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{pport}/{tok_a}/devtools/page/t-a"
    ))
    .await
    .expect("ws page");
    for (payload, expected_reason) in [
        (
            json!({"id": 30, "method": "Target.closeTarget", "params": {"targetId": "t-b"}}),
            "browser_method_denied",
        ),
        (
            json!({"id": 31, "method": "Target.attachToTarget", "params": {"targetId": "t-b", "flatten": true}}),
            "browser_method_denied",
        ),
        (
            json!({"id": 32, "method": "Target.exposeDevToolsProtocol", "params": {"targetId": "t-a"}}),
            "browser_method_denied",
        ),
        (
            json!({"id": 33, "sessionId": "sid-b", "method": "Runtime.evaluate", "params": {"expression": "1"}}),
            "unauthorized_cdp_session",
        ),
        (
            json!({"id": 36, "method": "Storage.getCookies", "params": {}}),
            "browser_method_denied",
        ),
        (
            json!({"id": 37, "method": "Browser.crash", "params": {}}),
            "browser_method_denied",
        ),
        (
            json!({"id": 38, "method": "Page.navigate", "params": {"url": format!("http://127.0.0.1:{chrome_port}/json/list")}}),
            "invalid_navigate_url",
        ),
        (
            json!({"id": 39, "method": "Fetch.continueRequest", "params": {"requestId": "r1", "url": format!("http://127.0.0.1:{pport}/{tok_a}/json/list")}}),
            "invalid_navigate_url",
        ),
        (
            json!({"id": 40, "method": "Page.setDownloadBehavior", "params": {"behavior": "allow", "downloadPath": "/tmp"}}),
            "browser_method_denied",
        ),
        (
            json!({"id": 34, "method": "Page.setDownloadBehavior", "params": {"behavior": "allow"}}),
            "browser_method_denied",
        ),
    ] {
        let resp = send_and_recv(&mut ws_page, payload.clone()).await;
        assert_eq!(
            resp["error"]["data"]["reason"], expected_reason,
            "page ws payload {payload}: {resp}"
        );
    }
    for payload in [
        json!({"id": 35, "method": "Network.getCookies", "params": {"urls": ["https://a.example"]}}),
    ] {
        let resp = send_and_recv(&mut ws_page, payload.clone()).await;
        assert!(
            resp.get("result").is_some(),
            "page ws 应放行 {payload}: {resp}"
        );
    }

    proxy.cleanup_all_tokens();
    proxy.shutdown_handle().notify_waiters();
    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
