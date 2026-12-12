use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn request_header(socket: &mut TcpStream) -> String {
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
        request.push(socket.read_u8().await.unwrap());
    }
    String::from_utf8(request).unwrap()
}

#[tokio::test]
async fn attach_retries_http_500_using_current_owned_page() {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("ws://127.0.0.1:{port}/devtools/page/target-a");
        let list = serde_json::json!([{
            "id": "target-a", "type": "page", "title": "测试页", "url": "about:blank",
            "webSocketDebuggerUrl": url,
        }]).to_string();
        let browser_url = format!("ws://127.0.0.1:{port}/devtools/browser/current");
        let version = serde_json::json!({"webSocketDebuggerUrl": browser_url}).to_string();
        let serve = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            assert!(request_header(&mut first).await.starts_with("GET /devtools/page/target-a"));
            first.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            drop(first);
            let (mut discovery, _) = listener.accept().await.unwrap();
            assert!(request_header(&mut discovery).await.starts_with("GET /json/list"));
            discovery.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{list}", list.len()).as_bytes()).await.unwrap();
            drop(discovery);
            let (mut instance, _) = listener.accept().await.unwrap();
            assert!(request_header(&mut instance).await.starts_with("GET /json/version"));
            instance.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{version}",version.len()).as_bytes()).await.unwrap();
            drop(instance);
            let (retry, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(retry).await.unwrap();
        });
        let dir = std::env::temp_dir().join(format!("mesh-cdp-connect-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let (tx, _) = broadcast::channel(8);
        let manager = WebPreviewManager::new(dir.clone(), tx);
        manager.last_port.store(port, Ordering::Relaxed);
        {
            let mut tabs = manager.tab_owners.lock().await;
            tabs.select_browser(&browser_url, true, &[]);
            tabs.register("target-a", "owner-a", None);
        }
        let endpoint = url.parse::<Uri>().unwrap();
        let connected = manager.connect_target_socket("owner-a", &url, &endpoint).await;
        assert!(connected.is_ok());
        drop(connected);
        serve.await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn cdp_targets_and_unmanaged_activate_isolate_unknown_and_concurrent_sessions() {
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::Message;

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let browser_url = format!("ws://127.0.0.1:{port}/devtools/browser/shared");
        let version = json!({ "webSocketDebuggerUrl": browser_url }).to_string();
        let initial_list = json!([
            {
                "id": "t-a", "type": "page", "title": "A", "url": "https://a.test",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t-a"),
            },
            {
                "id": "t-b", "type": "page", "title": "B", "url": "https://b.test",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t-b"),
            },
            {
                "id": "t-ext", "type": "page", "title": "Ext", "url": "https://ext.test",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t-ext"),
            },
            {
                "id": "t-blank", "type": "page", "title": "Blank", "url": "about:blank",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t-blank"),
            }
        ])
        .to_string();
        let created_c = json!({
            "id": "t-c", "type": "page", "title": "C", "url": "about:blank",
            "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t-c"),
        })
        .to_string();

        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        let Ok((mut socket, _)) = accepted else { break };
                        let version = version.clone();
                        let list = initial_list.clone();
                        let created = created_c.clone();
                        tokio::spawn(async move {
                            let mut peek = [0u8; 512];
                            let Ok(n) = socket.peek(&mut peek).await else { return };
                            let head = String::from_utf8_lossy(&peek[..n]).to_ascii_lowercase();
                            if head.contains("upgrade: websocket") {
                                if let Ok(mut ws) = tokio_tungstenite::accept_async(socket).await {
                                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                                        if let Ok(cmd) = serde_json::from_str::<Value>(&text)
                                            && let Some(id) = cmd.get("id").and_then(Value::as_u64)
                                        {
                                            let _ = ws.send(Message::Text(
                                                json!({ "id": id, "result": {} }).to_string().into()
                                            )).await;
                                        }
                                    }
                                }
                                return;
                            }
                            let req = request_header(&mut socket).await;
                            let body = if req.starts_with("GET /json/version") {
                                version
                            } else if req.starts_with("GET /json/list") {
                                list
                            } else if req.starts_with("PUT /json/new") || req.starts_with("GET /json/new") {
                                created
                            } else {
                                "{}".into()
                            };
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                        });
                    }
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("mesh-web-conn-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let (tx, _) = broadcast::channel(16);
        let manager = WebPreviewManager::new(dir.clone(), tx);
        manager.last_port.store(port, Ordering::Relaxed);
        {
            let mut tabs = manager.tab_owners.lock().await;
            tabs.select_browser(&browser_url, false, &[]);
            tabs.register("t-a", "root-a", Some("https://a.test"));
            tabs.register("t-b", "root-b", Some("https://b.test"));
            tabs.note_interaction("root-a");
        }

        let a_targets = manager.cdp_targets(port, Some("root-a")).await.unwrap();
        assert_eq!(a_targets.len(), 1);
        assert_eq!(a_targets[0].id, "t-a");
        let b_targets = manager.cdp_targets(port, Some("root-b")).await.unwrap();
        assert_eq!(b_targets.len(), 1);
        assert_eq!(b_targets[0].id, "t-b");

        // 外部浏览器上无归属空白页不能被新会话抢占，应新建自有标签。
        let c_targets = manager
            .activate_browser(port, false, Some("root-c"))
            .await
            .unwrap();
        assert_eq!(c_targets.len(), 1);
        assert_eq!(c_targets[0].id, "t-c");
        assert_eq!(manager.tab_owners.lock().await.owner_of("t-blank"), None);

        manager.monitor.lock().await.take();
        let _ = stop_tx.send(());
        server.await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cdp_attach_verifies_ownership_and_allows_parent_view_and_reconnect() {
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (path_tx, mut path_rx) = mpsc::unbounded_channel::<String>();
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        let Ok((socket, _)) = accepted else { break };
                        let path_tx = path_tx.clone();
                        tokio::spawn(async move {
                            let mut captured = String::new();
                            let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(
                                socket,
                                |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                                    captured = req.uri().path().to_owned();
                                    Ok(resp)
                                },
                            )
                            .await else {
                                return;
                            };
                            let _ = path_tx.send(captured);
                            while let Some(Ok(Message::Text(text))) = ws.next().await {
                                let Ok(cmd) = serde_json::from_str::<Value>(&text) else {
                                    continue;
                                };
                                let Some(id) = cmd.get("id").and_then(Value::as_u64) else {
                                    continue;
                                };
                                let result = if cmd.get("method").and_then(Value::as_str)
                                    == Some("Page.captureScreenshot")
                                {
                                    json!({ "data": "iVBORw0KGgo=" })
                                } else {
                                    json!({})
                                };
                                let _ = ws
                                    .send(Message::Text(
                                        json!({ "id": id, "result": result }).to_string().into(),
                                    ))
                                    .await;
                            }
                        });
                    }
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("mesh-web-attach-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let (tx, _) = broadcast::channel(16);
        let manager = WebPreviewManager::new(dir.clone(), tx);
        let browser_url = format!("ws://127.0.0.1:{port}/devtools/browser/shared");
        manager.last_port.store(port, Ordering::Relaxed);
        {
            let mut tabs = manager.tab_owners.lock().await;
            tabs.select_browser(&browser_url, true, &[]);
            tabs.register("t-a", "root-a", Some("https://a.test"));
            tabs.register("t-b", "root-b", Some("https://b.test"));
        }

        let vp = CdpViewport::from_request(800, 600, Some(1), Some(false));
        let ws_a = format!("ws://127.0.0.1:{port}/devtools/page/t-a");
        let ws_b = format!("ws://127.0.0.1:{port}/devtools/page/t-b");
        let ws_unowned = format!("ws://127.0.0.1:{port}/devtools/page/t-unowned");
        let other_port = if port == u16::MAX { port - 1 } else { port + 1 };
        let ws_wrong_port = format!("ws://127.0.0.1:{other_port}/devtools/page/t-a");

        // 禁止接管其他会话、无主页面、浏览器级地址或非当前实例端口。
        assert!(
            manager
                .cdp_attach("root-a", "root-a", "tab-foreign", &ws_b, vp)
                .await
                .is_err()
        );
        assert!(
            manager
                .cdp_attach("root-a", "root-a", "tab-unowned", &ws_unowned, vp)
                .await
                .is_err()
        );
        assert!(
            manager
                .cdp_attach("root-a", "root-a", "tab-browser", &browser_url, vp)
                .await
                .is_err()
        );
        assert!(
            manager
                .cdp_attach("root-a", "root-a", "tab-port", &ws_wrong_port, vp)
                .await
                .is_err()
        );
        assert!(path_rx.try_recv().is_err(), "拒绝的附着不得发起 CDP 连接");

        // 子会话附着本根会话标签；其他会话尝试撞同 tab_id 不得挤掉合法流。
        manager
            .cdp_attach("child-a", "root-a", "stream-a", &ws_a, vp)
            .await
            .unwrap();
        assert_eq!(path_rx.recv().await.as_deref(), Some("/devtools/page/t-a"));
        assert!(
            manager
                .cdp_attach("root-b", "root-b", "stream-a", &ws_b, vp)
                .await
                .is_err()
        );
        assert!(manager.cdp_resize("stream-a", vp).await.is_ok());

        // 父会话查看子会话页面，以及同会话重连，均应成功。
        manager
            .cdp_attach("root-a", "root-a", "stream-a", &ws_a, vp)
            .await
            .unwrap();
        assert_eq!(path_rx.recv().await.as_deref(), Some("/devtools/page/t-a"));
        manager
            .cdp_attach("root-a", "root-a", "stream-a", &ws_a, vp)
            .await
            .unwrap();
        assert_eq!(path_rx.recv().await.as_deref(), Some("/devtools/page/t-a"));

        manager.cdp_detach("stream-a").await;
        let _ = stop_tx.send(());
        server.await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    })
    .await
    .unwrap();
}
