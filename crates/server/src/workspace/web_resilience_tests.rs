//! 桌面端内置浏览器注册、上游 Bearer 令牌透传、CDP 代理隔离与会话清理回归测试。

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

use super::{WebPreviewManager, validate_upstream_token};
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_proxy::WebCdpProxy;

pub(in crate::workspace) async fn write_json(socket: &mut TcpStream, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(resp.as_bytes()).await;
}

pub(in crate::workspace) async fn spawn_mock_cdp<W, WF, H, HF>(
    expected_token: &'static str,
    on_ws: W,
    on_http: H,
) -> u16
where
    W: Fn(WebSocketStream<TcpStream>, u16) -> WF + Send + Sync + 'static,
    WF: Future<Output = ()> + Send + 'static,
    H: Fn(TcpStream, String, u16) -> HF + Send + Sync + 'static,
    HF: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let on_ws = Arc::new(on_ws);
    let on_http = Arc::new(on_http);
    tokio::spawn(async move {
        let auth_expected = format!("Bearer {expected_token}");
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut peek_buf = [0u8; 4096];
            let Ok(n) = socket.peek(&mut peek_buf).await else {
                continue;
            };
            let head = String::from_utf8_lossy(&peek_buf[..n]).into_owned();
            let head_lower = head.to_ascii_lowercase();
            let expected_lower = format!("authorization: {}", auth_expected.to_ascii_lowercase());
            if !head_lower.contains(&expected_lower) {
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                continue;
            }
            if head_lower.contains("upgrade: websocket") {
                let on_ws = Arc::clone(&on_ws);
                let expected = auth_expected.clone();
                tokio::spawn(async move {
                    let ws = tokio_tungstenite::accept_hdr_async(
                        socket,
                        move |req: &Request, resp: Response| {
                            let ok = req
                                .headers()
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                == Some(expected.as_str());
                            if ok {
                                Ok(resp)
                            } else {
                                let mut err = tokio_tungstenite::tungstenite::handshake::server::ErrorResponse::new(Some("unauthorized".into()));
                                *err.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED;
                                Err(err)
                            }
                        },
                    )
                    .await;
                    if let Ok(ws) = ws {
                        on_ws(ws, port).await;
                    }
                });
            } else {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let first = head.lines().next().unwrap_or("").to_owned();
                let on_http = Arc::clone(&on_http);
                tokio::spawn(async move {
                    on_http(socket, first, port).await;
                });
            }
        }
    });
    port
}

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
) -> Value {
    let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .expect("timeout")
        .expect("msg")
        .expect("ok");
    serde_json::from_str(&msg.into_text().expect("txt")).expect("json")
}

async fn mock_desktop_cdp_server(
    page_id: &str,
    expected_token: &str,
) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let closed_tabs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let closed_bg = Arc::clone(&closed_tabs);
    let pid = page_id.to_owned();
    let expected_auth = format!("Bearer {expected_token}");

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut peek_buf = [0u8; 4096];
            let Ok(n) = socket.peek(&mut peek_buf).await else {
                continue;
            };
            let head = String::from_utf8_lossy(&peek_buf[..n]).into_owned();
            let head_lower = head.to_ascii_lowercase();
            let expected_lower = format!("authorization: {}", expected_auth.to_ascii_lowercase());
            if !head_lower.contains(&expected_lower) {
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                continue;
            }
            if head_lower.contains("upgrade: websocket") {
                let auth = expected_auth.clone();
                tokio::spawn(async move {
                    let ws = tokio_tungstenite::accept_hdr_async(
                        socket,
                        move |req: &Request, resp: Response| {
                            let ok = req
                                .headers()
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                == Some(auth.as_str())
                                && matches!(
                                    req.headers().get("x-mesh-owner").and_then(|v| v.to_str().ok()),
                                    Some("sess-a" | "sess-b")
                                );
                            if ok {
                                Ok(resp)
                            } else {
                                let mut err = tokio_tungstenite::tungstenite::handshake::server::ErrorResponse::new(Some("unauthorized".into()));
                                *err.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED;
                                Err(err)
                            }
                        },
                    )
                    .await;
                    if let Ok(mut ws) = ws {
                        while let Some(Ok(Message::Text(text))) = ws.next().await {
                            let v: Value = serde_json::from_str(&text).unwrap_or_default();
                            let id = v.get("id").and_then(Value::as_u64).unwrap_or(1);
                            let _ = ws
                                .send(Message::Text(
                                    json!({"id": id, "result": {}}).to_string().into(),
                                ))
                                .await;
                        }
                    }
                });
            } else {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let path = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");
                let body = if path.starts_with("/json/version") {
                    json!({
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/b1")
                    })
                    .to_string()
                } else if let Some(tid) = path.strip_prefix("/json/close/") {
                    closed_bg.lock().expect("closed").push(tid.to_owned());
                    "\"Target is closing\"".to_owned()
                } else {
                    json!([{
                        "id": pid, "meshOwner":"sess-a", "meshReclaimable":false,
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
            }
        }
    });
    (port, closed_tabs)
}

#[test]
fn desktop_browser_registration_validates_ownership_ports_and_token() {
    let dir = std::env::temp_dir().join(format!("mesh-web-reg-{}", uuid::Uuid::new_v4()));
    let mgr = WebPreviewManager::new(dir.clone());
    mgr.set_proxy_port(41000);
    mgr.add_blocked_loopback_port(39771);

    // 未注册时必须返回明确的桌面端未连接错误（零外部 Chrome 扫描）。
    let err = mgr.desktop_browser_upstream().unwrap_err().to_string();
    assert!(err.contains("桌面端内置浏览器未连接"), "got: {err}");

    // 禁止注册到代理端口或内部监听端口（防回环自循环/SSRF）。
    assert!(
        mgr.register_desktop_browser(uuid::Uuid::new_v4(), 41000, None)
            .is_err()
    );
    assert!(
        mgr.register_desktop_browser(uuid::Uuid::new_v4(), 39771, None)
            .is_err()
    );

    // 拒绝空串、纯空白及包含控制字符的令牌。
    for bad in ["", "   ", "tok\r\nX-Inject: 1", "tok space"] {
        assert!(
            mgr.register_desktop_browser(uuid::Uuid::new_v4(), 9333, Some(bad.into()))
                .is_err(),
            "必须拒绝非法令牌: {bad:?}"
        );
    }

    let c1 = uuid::Uuid::new_v4();
    let c2 = uuid::Uuid::new_v4();
    mgr.register_desktop_browser(c1, 9333, Some("tok-1".into()))
        .expect("register c1");
    assert_eq!(
        mgr.desktop_browser_upstream().expect("upstream"),
        (9333, Some("tok-1".into()))
    );
    assert!(mgr.blocked_loopback_ports().contains(&9333));

    // 其他连接断开或 port=0 不得注销当前连接。
    mgr.unregister_desktop_browser_for_conn(c2);
    mgr.register_desktop_browser(c2, 0, None).expect("noop");
    assert!(mgr.desktop_browser_upstream().is_ok());

    // 新连接覆盖注册后旧连接断开不影响新注册，且会清理旧目标账本。
    mgr.register_session_target("t-old", "sess-a");
    mgr.register_desktop_browser(c2, 9444, Some("tok-2".into()))
        .expect("overwrite c2");
    assert!(!mgr.is_target_owned("t-old", "sess-a"));
    mgr.unregister_desktop_browser_for_conn(c1);
    assert_eq!(
        mgr.desktop_browser_upstream().expect("upstream c2"),
        (9444, Some("tok-2".into()))
    );

    // 归属连接以 port=0 注销或断连时立即清空注册。
    mgr.register_desktop_browser(c2, 0, None)
        .expect("unregister");
    assert!(mgr.desktop_browser_upstream().is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cdp_proxy_forwards_bearer_token_and_enforces_isolation_and_revocation() {
    let dir = std::env::temp_dir().join(format!("mesh-web-lockws-{}", uuid::Uuid::new_v4()));
    let mgr = WebPreviewManager::new(dir.clone());
    let (up_port, closed_tabs) = mock_desktop_cdp_server("t-lock", "up-secret").await;
    let conn = uuid::Uuid::new_v4();
    mgr.register_desktop_browser(conn, up_port, Some("up-secret".into()))
        .expect("register");

    let proxy = WebCdpProxy::start(mgr.clone()).await.expect("start proxy");
    let ep_a = proxy.endpoint_for_owner("sess-a");
    let ep_b = proxy.endpoint_for_owner("sess-b");
    let uri_a: tokio_tungstenite::tungstenite::http::Uri = ep_a.parse().expect("uri a");
    let uri_b: tokio_tungstenite::tungstenite::http::Uri = ep_b.parse().expect("uri b");
    let port = uri_a.port_u16().expect("port");
    let tok_a = uri_a.path().trim_matches('/');
    let tok_b = uri_b.path().trim_matches('/');

    // 非法代理令牌必须返回 403。
    assert!(
        http_get_text(port, "/wrong-token/json/list")
            .await
            .starts_with("HTTP/1.1 403")
    );

    // 登记 t-lock 归属 sess-a，验证 /json/list 与 /json/version 均透传上游 Bearer 并按会话过滤。
    mgr.register_session_target("t-lock", "sess-a");
    mgr.unregister_desktop_browser_for_conn(conn);
    mgr.register_desktop_browser(uuid::Uuid::new_v4(), up_port, Some("up-secret".into()))
        .expect("重新注册");
    assert!(!mgr.is_target_owned("t-lock", "sess-a"));
    let list_a = http_get_text(port, &format!("/{tok_a}/json/list")).await;
    assert!(list_a.starts_with("HTTP/1.1 200"), "got: {list_a}");
    assert!(list_a.contains(&format!(
        "ws://127.0.0.1:{port}/{tok_a}/devtools/page/t-lock"
    )));
    let list_b = http_get_text(port, &format!("/{tok_b}/json/list")).await;
    assert!(list_b.starts_with("HTTP/1.1 200"), "got: {list_b}");
    assert!(!list_b.contains("t-lock"));

    // mcp_for_owner 不得将 bearer token 放进 args。
    let mcp = proxy.mcp_for_owner("sess-a", &dir).expect("mcp_for_owner");
    assert!(mcp.args.iter().all(|a| !a.contains(tok_a)));
    assert!(
        mcp.env
            .iter()
            .any(|(k, v)| k == "MESH_BROWSER_CDP_TOKEN_FILE" && std::path::Path::new(v).is_file())
    );

    // 跨会话直连他会话页面 WS 必须在握手阶段被 403 拒绝。
    assert!(
        tokio_tungstenite::connect_async(format!(
            "ws://127.0.0.1:{port}/{tok_b}/devtools/page/t-lock"
        ))
        .await
        .is_err()
    );

    // 自有页面 WS 携带 Bearer 连上上游并可正常执行白名单指令。
    let (mut ws_a, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/{tok_a}/devtools/page/t-lock"
    ))
    .await
    .expect("ws a");
    ws_a.send(Message::Text(
        json!({"id": 20, "method": "DOM.getDocument", "params": {}})
            .to_string()
            .into(),
    ))
    .await
    .expect("send dom");
    let v20 = recv_ws_json(&mut ws_a).await;
    assert!(v20.get("result").is_some(), "DOM.getDocument 应放行: {v20}");

    // SSRF 防线：禁止导航到已注册桌面端浏览器调试端口与代理端口。
    for bad_url in [
        format!("http://127.0.0.1:{up_port}/json/list"),
        format!("http://127.0.0.1:{port}/{tok_a}/json/list"),
        "file:///Users/demo/page.html".to_owned(),
    ] {
        ws_a.send(Message::Text(
            json!({"id": 21, "method": "Page.navigate", "params": {"url": bad_url}})
                .to_string()
                .into(),
        ))
        .await
        .expect("send bad url");
        let v = recv_ws_json(&mut ws_a).await;
        assert_eq!(v["error"]["data"]["reason"], "invalid_navigate_url");
    }

    // 浏览器级 WS：错误 browser id 被拒，合法 browser id 放行且隔离危险指令。
    assert!(
        tokio_tungstenite::connect_async(format!(
            "ws://127.0.0.1:{port}/{tok_b}/devtools/browser/other-instance"
        ))
        .await
        .is_err()
    );
    let (mut ws_b, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/{tok_b}/devtools/browser/b1"
    ))
    .await
    .expect("ws b browser");
    ws_b.send(Message::Text(
        json!({"id": 5, "method": "Browser.close", "params": {}})
            .to_string()
            .into(),
    ))
    .await
    .expect("send close");
    assert_eq!(
        recv_ws_json(&mut ws_b).await["error"]["data"]["reason"],
        "browser_method_denied"
    );

    // 归档清理会话时携带 Bearer 调用 GET /json/close/{id} 并移除归属记录。
    mgr.cleanup_session_owner("sess-a").await;
    assert!(!mgr.is_target_owned("t-lock", "sess-a"));
    assert_eq!(closed_tabs.lock().expect("closed").as_slice(), ["t-lock"]);

    // revoke_owner 后未 reopen 前禁止重签令牌与落盘 .token，显式 reopen_owner 后恢复。
    proxy.revoke_owner("sess-a");
    assert!(proxy.endpoint_for_owner("sess-a").is_empty());
    assert!(proxy.mcp_for_owner("sess-a", &dir).is_none());
    let closed_a = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(item) = ws_a.next().await {
            if matches!(item, Ok(Message::Close(_)) | Err(_)) {
                return true;
            }
        }
        true
    })
    .await
    .expect("revoke_owner timeout");
    assert!(closed_a);
    proxy.reopen_owner("sess-a");
    assert!(!proxy.endpoint_for_owner("sess-a").is_empty());
    assert!(proxy.mcp_for_owner("sess-a", &dir).is_some());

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
    .expect("revoke_all timeout");
    assert!(closed_b);

    proxy.cleanup_all_tokens();
    proxy.shutdown_handle().notify_waiters();
    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn validate_upstream_token_enforces_length_limit() {
    assert!(validate_upstream_token(Some("a".repeat(4096))).is_ok());
    assert!(matches!(
        validate_upstream_token(Some("a".repeat(4097))),
        Err(WorkspaceError::InvalidPath(_))
    ));
}

#[tokio::test]
async fn create_browser_context_reserves_globally_across_conns_and_releases_on_disconnect() {
    use crate::workspace::web_quota::MAX_TRACKED_BROWSER_CONTEXTS;
    use tokio::sync::{Notify, mpsc};

    let (seen_tx, mut seen_rx) = mpsc::channel::<i64>(4);
    let stop_up = Arc::new(Notify::new());
    let up_listener = TcpListener::bind("127.0.0.1:0").await.expect("up bind");
    let up_port = up_listener.local_addr().expect("up addr").port();
    let stop_up_srv = Arc::clone(&stop_up);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop_up_srv.notified() => break,
                accepted = up_listener.accept() => {
                    let Ok((mut sock, _)) = accepted else { break };
                    let seen_tx = seen_tx.clone();
                    let stop_conn = Arc::clone(&stop_up_srv);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let Ok(n) = sock.peek(&mut buf).await else { return };
                        if n == 0 { return; }
                        let req = String::from_utf8_lossy(&buf[..n]);
                        if req.contains("GET /json/version") {
                            let _ = sock.read(&mut buf[..n]).await;
                            write_json(&mut sock, &format!(r#"{{"webSocketDebuggerUrl":"ws://127.0.0.1:{up_port}/devtools/browser/b1"}}"#)).await;
                            return;
                        }
                        if let Ok(ws) = tokio_tungstenite::accept_async(sock).await {
                            let (_, mut rx) = ws.split();
                            loop {
                                tokio::select! {
                                    _ = stop_conn.notified() => break,
                                    msg = rx.next() => match msg {
                                        Some(Ok(Message::Text(t))) => {
                                            if let Ok(v) = serde_json::from_str::<Value>(&t)
                                                && let Some(id) = v.get("id").and_then(Value::as_i64)
                                            {
                                                let _ = seen_tx.send(id).await;
                                            }
                                        }
                                        Some(Ok(_)) => {}
                                        _ => break,
                                    }
                                }
                            }
                        }
                    });
                }
            }
        }
    });

    let dir = std::env::temp_dir().join(format!("mesh-ctx-r8-{}", uuid::Uuid::new_v4()));
    let mgr = WebPreviewManager::new(dir.clone());
    mgr.register_desktop_browser(uuid::Uuid::new_v4(), up_port, None)
        .expect("register");
    for i in 0..(MAX_TRACKED_BROWSER_CONTEXTS - 1) {
        mgr.record_browser_context_owner(&format!("ctx-{i}"), "seed");
    }
    let proxy = WebCdpProxy::start(mgr.clone()).await.expect("proxy");
    let ep_a = proxy.endpoint_for_owner("sess-a");
    let ep_b = proxy.endpoint_for_owner("sess-b");
    let uri_a: tokio_tungstenite::tungstenite::http::Uri = ep_a.parse().expect("uri a");
    let uri_b: tokio_tungstenite::tungstenite::http::Uri = ep_b.parse().expect("uri b");
    let port = uri_a.port_u16().expect("port");
    let tok_a = uri_a.path().trim_matches('/');
    let tok_b = uri_b.path().trim_matches('/');

    let (mut ws_a, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/{tok_a}/devtools/browser/b1"
    ))
    .await
    .expect("ws a");
    ws_a.send(Message::Text(
        json!({"id": 1, "method": "Target.createBrowserContext", "params": {}})
            .to_string()
            .into(),
    ))
    .await
    .expect("send a");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
            .await
            .expect("recv timeout"),
        Some(1)
    );

    let (mut ws_b, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/{tok_b}/devtools/browser/b1"
    ))
    .await
    .expect("ws b");
    ws_b.send(Message::Text(
        json!({"id": 2, "method": "Target.createBrowserContext", "params": {}})
            .to_string()
            .into(),
    ))
    .await
    .expect("send b blocked");
    assert_eq!(
        recv_ws_json(&mut ws_b).await["error"]["data"]["reason"],
        "cdp_context_limit"
    );

    // 断开连接 A 后全局预占必须回收，连接 B 重试可成功转发到上游。
    let _ = ws_a.close(None).await;
    drop(ws_a);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(generation) = mgr.try_reserve_browser_context("sess-b") {
            mgr.release_pending_browser_context(generation);
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "断连未回收预占");
        tokio::task::yield_now().await;
    }
    ws_b.send(Message::Text(
        json!({"id": 3, "method": "Target.createBrowserContext", "params": {}})
            .to_string()
            .into(),
    ))
    .await
    .expect("send b retry");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
            .await
            .expect("recv retry timeout"),
        Some(3)
    );

    stop_up.notify_waiters();
    proxy.cleanup_all_tokens();
    proxy.shutdown_handle().notify_waiters();
    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
