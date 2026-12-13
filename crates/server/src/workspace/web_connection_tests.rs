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

async fn write_http_ok(socket: &mut TcpStream, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(resp.as_bytes()).await;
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

        // 新会话接入时仅返回其名下已有标签（为 0 时保持为空，不抢占无归属空白页也不自动新建）；仅显式新建才打开自有标签。
        let c_targets = manager
            .activate_browser(port, false, Some("root-c"))
            .await
            .unwrap();
        assert!(c_targets.is_empty());
        assert_eq!(manager.tab_owners.lock().await.owner_of("t-blank"), None);
        let created_target = manager
            .cdp_new_tab(port, None, Some("root-c"))
            .await
            .unwrap();
        assert_eq!(created_target.id, "t-c");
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

#[tokio::test]
async fn archive_detaches_child_stream_closes_tabs_and_silences_disconnect_callback() {
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio::sync::Notify;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let browser_url = format!("ws://127.0.0.1:{port}/devtools/browser/archive-shared");
        let version = Arc::new(Mutex::new(json!({ "webSocketDebuggerUrl": browser_url }).to_string()));
        let (attached_tx, mut attached_rx) = mpsc::unbounded_channel::<String>();
        let (closed_tx, mut closed_rx) = mpsc::unbounded_channel::<String>();
        let (ws_done_tx, mut ws_done_rx) = mpsc::unbounded_channel::<String>();
        let ws_close = Arc::new(Mutex::new(HashMap::<String, Arc<Notify>>::new()));
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

        let (version_srv, ws_close_srv) = (Arc::clone(&version), Arc::clone(&ws_close));
        let server = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        let Ok((mut socket, _)) = accepted else { break };
                        let (version, ws_close) = (Arc::clone(&version_srv), Arc::clone(&ws_close_srv));
                        let (attached_tx, closed_tx, ws_done_tx) = (attached_tx.clone(), closed_tx.clone(), ws_done_tx.clone());
                        tokio::spawn(async move {
                            let mut peek = [0u8; 512];
                            let Ok(n) = socket.peek(&mut peek).await else { return };
                            if String::from_utf8_lossy(&peek[..n]).to_ascii_lowercase().contains("upgrade: websocket") {
                                let mut path = String::new();
                                let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(
                                    socket,
                                    |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                                        path = req.uri().path().to_owned();
                                        Ok(resp)
                                    },
                                ).await else { return };
                                let tid = path.strip_prefix("/devtools/page/").unwrap_or("").to_owned();
                                let notify = ws_close.lock().await.entry(tid.clone()).or_insert_with(|| Arc::new(Notify::new())).clone();
                                let _ = attached_tx.send(tid.clone());
                                loop {
                                    tokio::select! {
                                        _ = notify.notified() => {
                                            let _ = ws.send(Message::Close(None)).await;
                                            while matches!(ws.next().await, Some(Ok(_))) {}
                                            break;
                                        }
                                        msg = ws.next() => {
                                            let Some(Ok(Message::Text(text))) = msg else { break };
                                            let Ok(cmd) = serde_json::from_str::<Value>(&text) else { continue };
                                            let Some(id) = cmd.get("id").and_then(Value::as_u64) else { continue };
                                            let result = if cmd.get("method").and_then(Value::as_str) == Some("Page.captureScreenshot") {
                                                json!({ "data": "iVBORw0KGgo=" })
                                            } else {
                                                json!({})
                                            };
                                            let _ = ws.send(Message::Text(json!({ "id": id, "result": result }).to_string().into())).await;
                                        }
                                    }
                                }
                                let _ = ws_done_tx.send(tid);
                                return;
                            }
                            let req = request_header(&mut socket).await;
                            let first = req.lines().next().unwrap_or("");
                            let body = if first.starts_with("GET /json/version ") {
                                version.lock().await.clone()
                            } else if let Some(rest) = first.strip_prefix("GET /json/close/") {
                                let tid = rest.split_whitespace().next().unwrap_or("").to_owned();
                                if let Some(notify) = ws_close.lock().await.get(&tid).cloned() {
                                    notify.notify_waiters();
                                }
                                let _ = closed_tx.send(tid);
                                "Target is closing".into()
                            } else {
                                "{}".into()
                            };
                            write_http_ok(&mut socket, &body).await;
                        });
                    }
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("mesh-web-archive-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let (tx, mut rx) = broadcast::channel(32);
        let manager = WebPreviewManager::new(dir.clone(), tx);
        manager.last_port.store(port, Ordering::Relaxed);
        {
            let mut tabs = manager.tab_owners.lock().await;
            tabs.select_browser(&browser_url, true, &[]);
            tabs.register("t-a", "root-a", Some("https://a.test"));
            tabs.register("t-b", "root-b", Some("https://b.test"));
            tabs.register("t-d", "root-d", Some("https://d.test"));
        }

        let vp = CdpViewport::from_request(800, 600, Some(1), Some(false));
        for (sid, oid, tab, tid) in [
            ("child-a", "root-a", "stream-child-a", "t-a"),
            ("root-b", "root-b", "stream-b", "t-b"),
            ("root-d", "root-d", "stream-d", "t-d"),
        ] {
            let ws_url = format!("ws://127.0.0.1:{port}/devtools/page/{tid}");
            manager.cdp_attach(sid, oid, tab, &ws_url, vp).await.unwrap();
            assert_eq!(attached_rx.recv().await.as_deref(), Some(tid));
        }

        // 模拟根会话归档清理路径：detach_for_session("root-a") + close_tabs_for_owner("root-a")。
        manager.detach_for_session("root-a").await;
        manager.close_tabs_for_owner("root-a").await;
        assert_eq!(closed_rx.recv().await.as_deref(), Some("t-a"));
        assert_eq!(ws_done_rx.recv().await.as_deref(), Some("t-a"));
        assert!(!manager.cdp_tabs.lock().await.contains_key("stream-child-a"));
        assert!(manager.cdp_tabs.lock().await.contains_key("stream-b"));
        assert_eq!(manager.tab_owners.lock().await.owner_of("t-a"), None);
        assert_eq!(manager.tab_owners.lock().await.owner_of("t-b"), Some("root-b"));
        assert!(manager.cdp_resize("stream-b", vp).await.is_ok());

        // 若归属已移除而流尚未被显式 detach，退出回调仍须清理句柄且不得发送 WebPreviewFailed。
        manager.tab_owners.lock().await.remove("t-d");
        ws_close.lock().await.get("t-d").unwrap().notify_waiters();
        assert_eq!(ws_done_rx.recv().await.as_deref(), Some("t-d"));
        while manager.cdp_tabs.lock().await.contains_key("stream-d") {
            tokio::task::yield_now().await;
        }
        while let Ok(env) = rx.try_recv() {
            assert!(
                !matches!(env.event, Event::WebPreviewFailed { .. } | Event::WebTargetsChanged { .. }),
                "归档清理不应触发异常预览失败或刷新事件: {:?}",
                env.event
            );
        }

        // Hub 重启后 last_port=0 时归档：同一实例仍在运行应关闭旧页；实例已换则只清记录。
        let (tx2, _) = broadcast::channel(8);
        let restarted = WebPreviewManager::new(dir.clone(), tx2);
        assert_eq!(restarted.last_port.load(Ordering::Relaxed), 0);
        restarted.close_tabs_for_owner("root-b").await;
        assert_eq!(closed_rx.recv().await.as_deref(), Some("t-b"));

        *version.lock().await = json!({
            "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/other-instance")
        }).to_string();
        manager.tab_owners.lock().await.register("t-c", "root-c", Some("https://c.test"));
        manager.close_tabs_for_owner("root-c").await;
        assert_eq!(manager.tab_owners.lock().await.owner_of("t-c"), None);
        assert!(closed_rx.try_recv().is_err());

        manager.cdp_detach("stream-b").await;
        let _ = stop_tx.send(());
        server.await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn archive_racing_with_inflight_cdp_attach_rejects_commit_and_retry() {
    use tokio::sync::Notify;

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let browser_url = format!("ws://127.0.0.1:{port}/devtools/browser/attach-race");
        let version = serde_json::json!({ "webSocketDebuggerUrl": browser_url }).to_string();
        let (arrived_tx, mut arrived_rx) = mpsc::unbounded_channel::<String>();
        let (release_ok, release_err) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

        let (ok_srv, err_srv) = (Arc::clone(&release_ok), Arc::clone(&release_err));
        let server = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        let Ok((mut socket, _)) = accepted else { break };
                        let (version, arrived_tx) = (version.clone(), arrived_tx.clone());
                        let (release_ok, release_err) = (Arc::clone(&ok_srv), Arc::clone(&err_srv));
                        tokio::spawn(async move {
                            let mut peek = [0u8; 512];
                            let Ok(n) = socket.peek(&mut peek).await else { return };
                            if String::from_utf8_lossy(&peek[..n]).starts_with("GET /devtools/page/t-ok ") {
                                let _ = arrived_tx.send("t-ok".into());
                                release_ok.notified().await;
                                let _ = tokio_tungstenite::accept_async(socket).await;
                                return;
                            }
                            let req = request_header(&mut socket).await;
                            let first = req.lines().next().unwrap_or("");
                            if first.starts_with("GET /devtools/page/t-err ") {
                                let _ = arrived_tx.send("t-err".into());
                                release_err.notified().await;
                                let _ = socket.write_all(
                                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                ).await;
                                return;
                            }
                            assert!(!first.starts_with("GET /json/list "), "归档移除标签后不应再刷新 /json/list");
                            let body = if first.starts_with("GET /json/version ") { version } else { "{}".into() };
                            write_http_ok(&mut socket, &body).await;
                        });
                    }
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("mesh-web-race-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let (tx, mut rx) = broadcast::channel(16);
        let manager = WebPreviewManager::new(dir.clone(), tx);
        manager.last_port.store(port, Ordering::Relaxed);
        {
            let mut tabs = manager.tab_owners.lock().await;
            tabs.select_browser(&browser_url, true, &[]);
            tabs.register("t-ok", "root-ok", Some("https://ok.test"));
            tabs.register("t-err", "root-err", Some("https://err.test"));
        }

        let vp = CdpViewport::from_request(800, 600, Some(1), Some(false));
        for (owner, tab, tid, release) in [
            ("root-ok", "stream-ok", "t-ok", &release_ok),
            ("root-err", "stream-err", "t-err", &release_err),
        ] {
            let ws = format!("ws://127.0.0.1:{port}/devtools/page/{tid}");
            let mgr = manager.clone();
            let attach = tokio::spawn(async move { mgr.cdp_attach(owner, owner, tab, &ws, vp).await });
            assert_eq!(arrived_rx.recv().await.as_deref(), Some(tid));
            manager.detach_for_session(owner).await;
            manager.close_tabs_for_owner(owner).await;
            release.notify_waiters();
            assert!(attach.await.unwrap().is_err());
            assert!(!manager.cdp_tabs.lock().await.contains_key(tab));
        }
        assert!(rx.try_recv().is_err());

        let _ = stop_tx.send(());
        server.await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    })
    .await
    .unwrap();
}
