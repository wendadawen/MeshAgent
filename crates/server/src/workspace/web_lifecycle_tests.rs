use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mesh_protocol::Event;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, broadcast, oneshot};
use tokio_tungstenite::tungstenite::Message;

use super::*;

async fn read_req(socket: &mut tokio::net::TcpStream) -> String {
    let mut buf = Vec::new();
    while !buf.ends_with(b"\r\n\r\n") && buf.len() < 8192 {
        let Ok(byte) = socket.read_u8().await else {
            break;
        };
        buf.push(byte);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test]
async fn closing_last_tab_keeps_targets_empty_until_explicit_new_tab() -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let browser_url = format!("ws://127.0.0.1:{port}/devtools/browser/managed-empty");
        let version = json!({ "webSocketDebuggerUrl": browser_url }).to_string();
        let pages = Arc::new(Mutex::new(vec![
            json!({
                "id": "t-init", "type": "page", "title": "Blank", "url": "about:blank",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t-init"),
            }),
            json!({
                "id": "t-only", "type": "page", "title": "Docs", "url": "https://docs.test",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t-only"),
            }),
        ]));
        let new_tab_calls = Arc::new(AtomicUsize::new(0));
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

        let (pages_srv, new_calls_srv) = (Arc::clone(&pages), Arc::clone(&new_tab_calls));
        let server = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        let Ok((mut socket, _)) = accepted else { break };
                        let version = version.clone();
                        let pages = Arc::clone(&pages_srv);
                        let new_calls = Arc::clone(&new_calls_srv);
                        tokio::spawn(async move {
                            let mut peek = [0u8; 512];
                            let Ok(n) = socket.peek(&mut peek).await else { return };
                            if String::from_utf8_lossy(&peek[..n]).to_ascii_lowercase().contains("upgrade: websocket") {
                                if let Ok(mut ws) = tokio_tungstenite::accept_async(socket).await {
                                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                                        if let Ok(cmd) = serde_json::from_str::<Value>(&text)
                                            && let Some(id) = cmd.get("id").and_then(Value::as_u64)
                                        {
                                            let _ = ws.send(Message::Text(json!({ "id": id, "result": {} }).to_string().into())).await;
                                        }
                                    }
                                }
                                return;
                            }
                            let req = read_req(&mut socket).await;
                            let first = req.lines().next().unwrap_or("");
                            let body = if first.starts_with("GET /json/version ") {
                                version
                            } else if first.starts_with("GET /json/list ") {
                                Value::Array(pages.lock().await.clone()).to_string()
                            } else if let Some(rest) = first.strip_prefix("GET /json/close/") {
                                let tid = rest.split_whitespace().next().unwrap_or("");
                                pages.lock().await.retain(|item| item.get("id").and_then(Value::as_str) != Some(tid));
                                "Target is closing".into()
                            } else if first.starts_with("PUT /json/new") || first.starts_with("GET /json/new") {
                                let n = new_calls.fetch_add(1, Ordering::SeqCst) + 1;
                                let id = format!("t-new-{n}");
                                let item = json!({
                                    "id": id, "type": "page", "title": "New", "url": "about:blank",
                                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t-new-{n}"),
                                });
                                pages.lock().await.push(item.clone());
                                item.to_string()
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

        let dir = std::env::temp_dir().join(format!("mesh-web-empty-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).map_err(|e| e.to_string())?;
        let (tx, mut rx) = broadcast::channel(16);
        let manager = WebPreviewManager::new(dir.clone(), tx);
        manager.last_port.store(port, Ordering::Relaxed);
        {
            let mut owners = manager.tab_owners.lock().await;
            owners.select_browser(&browser_url, &[]);
            owners.register("t-only", "root-a", Some("https://docs.test"));
        }

        let before = manager
            .activate_browser(port, "root-a")
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].id, "t-only");

        // 关闭最后一个标签页后，再次 activate_browser / ensure_browser 不得自动补开 about:blank。
        manager
            .cdp_close_tab(port, "t-only")
            .await
            .map_err(|e| e.to_string())?;
        let changed = rx.try_recv().map_err(|e| e.to_string())?;
        assert!(matches!(
            changed.event,
            Event::WebTargetsChanged {
                ref owner_id,
                active_target_id: None
            } if owner_id == "root-a"
        ));
        let after_close = manager
            .activate_browser(port, "root-a")
            .await
            .map_err(|e| e.to_string())?;
        assert!(after_close.is_empty(), "关闭最后一个标签后 targets 必须保持为空");
        assert_eq!(new_tab_calls.load(Ordering::SeqCst), 0);

        // 只有显式调用 cdp_new_tab 才新建空白页。
        let created = manager
            .cdp_new_tab(port, None, "root-a")
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(created.id, "t-new-1");
        assert_eq!(new_tab_calls.load(Ordering::SeqCst), 1);
        let after_new = manager
            .activate_browser(port, "root-a")
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(after_new.len(), 1);
        assert_eq!(after_new[0].id, "t-new-1");

        manager.monitor.lock().await.take();
        let _ = stop_tx.send(());
        let _ = server.await;
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    })
    .await
    .map_err(|_| "测试超时".to_owned())?
}

#[tokio::test]
async fn rejects_missing_session_owner_for_browser_operations() {
    let dir = std::env::temp_dir().join(format!("mesh-web-owner-{}", uuid::Uuid::new_v4()));
    let (tx, _) = broadcast::channel(8);
    let manager = WebPreviewManager::new(dir.clone(), tx);
    assert!(matches!(
        manager.ensure_browser("").await,
        Err(WorkspaceError::InvalidPath(_))
    ));
    assert!(matches!(
        manager.ensure_browser("  ").await,
        Err(WorkspaceError::InvalidPath(_))
    ));
    assert!(matches!(
        manager.cdp_targets(9222, "").await,
        Err(WorkspaceError::InvalidPath(_))
    ));
    assert!(matches!(
        manager.cdp_new_tab(9222, None, "").await,
        Err(WorkspaceError::InvalidPath(_))
    ));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn healthy_shared_page_prevents_browser_restart() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let targets = json!([
            {"id":"failed", "type":"page","url":"https://example.test/failed","title":"failed",
             "webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/failed")},
            {"id":"healthy","type":"page","url":"https://example.test/healthy","title":"healthy",
             "webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/healthy")}
        ])
        .to_string();
        let (complete_tx, complete_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_req(&mut socket).await;
            assert!(request.starts_with("GET /json/list"));
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{targets}",
                        targets.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            drop(socket);
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let message = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let command: Value = serde_json::from_str(&message).unwrap();
            assert_eq!(command["method"], "Page.captureScreenshot");
            ws.send(Message::Text(
                json!({"id": command["id"], "result": {"data": "normal-frame"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            // 如果健康页面仍被误判故障，后续新建探针或重启会尝试额外访问 CDP。
            tokio::select! {
                result = listener.accept() => panic!("正常托管浏览器不应继续重启探测: {result:?}"),
                _ = complete_rx => {}
            }
        });
        let dir = std::env::temp_dir().join(format!("mesh-recovery-{}", uuid::Uuid::new_v4()));
        let (tx, _) = broadcast::channel(8);
        let manager = WebPreviewManager::new(dir.clone(), tx);
        manager.last_port.store(port, Ordering::Relaxed);
        manager
            .tab_owners
            .lock()
            .await
            .register("failed", "owner", Some("https://example.test/failed"));
        manager
            .recover_unhealthy_browser("owner", port, "failed")
            .await;
        complete_tx.send(()).unwrap();
        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn archived_owner_callback_does_not_probe_or_recover_browser() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (complete_tx, complete_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            tokio::select! {
                result = listener.accept() => {
                    panic!("已归档标签的迟到恢复回调不应再探测或重启浏览器: {result:?}")
                }
                _ = complete_rx => {}
            }
        });
        let dir =
            std::env::temp_dir().join(format!("mesh-recovery-archived-{}", uuid::Uuid::new_v4()));
        let (tx, mut rx) = broadcast::channel(8);
        let manager = WebPreviewManager::new(dir.clone(), tx);
        let browser_url = format!("ws://127.0.0.1:{port}/devtools/browser/shared");
        manager.last_port.store(port, Ordering::Relaxed);
        {
            let mut owners = manager.tab_owners.lock().await;
            owners.select_browser(&browser_url, &[]);
            owners.register("t-a", "root-a", Some("https://a.test"));
        }

        // 场景 1：归档已移除归属，迟到恢复回调必须直接退出且不消耗冷却窗口。
        manager.tab_owners.lock().await.take_owner_tabs("root-a");
        manager
            .recover_unhealthy_browser("root-a", port, "t-a")
            .await;
        assert_eq!(manager.last_recover_ms.load(Ordering::SeqCst), 0);
        assert!(rx.try_recv().is_err());

        // 场景 2：恢复回调等待 browser 锁期间，归档移除归属；
        // 拿锁后必须先核对归属再决定是否恢复，绝不探测/重启或重建已归档标签。
        manager
            .tab_owners
            .lock()
            .await
            .register("t-a", "root-a", Some("https://a.test"));
        let guard = manager.browser.lock().await;
        let recover = manager.recover_unhealthy_browser("root-a", port, "t-a");
        tokio::pin!(recover);
        assert!(futures_util::poll!(&mut recover).is_pending());
        manager.tab_owners.lock().await.take_owner_tabs("root-a");
        drop(guard);
        recover.await;

        assert_eq!(manager.last_recover_ms.load(Ordering::SeqCst), 0);
        assert_eq!(manager.tab_owners.lock().await.owner_of("t-a"), None);
        assert!(rx.try_recv().is_err());

        complete_tx.send(()).unwrap();
        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn monitor_attributes_opener_popups_including_initial_discover_and_ignores_unknown()
-> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(3), async {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let endpoint = format!("ws://127.0.0.1:{port}/devtools/browser/monitor-fixture");
        let (tx, mut rx) = broadcast::channel(16);
        let data = std::env::temp_dir().join(format!("mesh-web-mon-{}", uuid::Uuid::new_v4()));
        let manager = WebPreviewManager::new(data.clone(), tx);
        {
            let mut owners = manager.tab_owners.lock().await;
            owners.select_browser(&endpoint, &[]);
            owners.register("t-a", "root-a", Some("https://a.test"));
            owners.register("t-b", "root-b", Some("https://b.test"));
        }

        let (done_tx, done_rx) = oneshot::channel::<()>();
        let browser = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let req = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let cmd: Value = serde_json::from_str(&req).unwrap();
            assert_eq!(cmd["method"], "Target.setDiscoverTargets");
            // 握手回复前下发的初始目标事件，包含无 url 的 opener 弹窗与无来源页。
            for ev in [
                json!({
                    "method": "Target.targetCreated",
                    "params": { "targetInfo": {
                        "targetId": "t-init-pop", "type": "page", "openerId": "t-a"
                    }}
                }),
                json!({
                    "method": "Target.targetCreated",
                    "params": { "targetInfo": {
                        "targetId": "t-unknown", "type": "page", "url": "https://ext.test"
                    }}
                }),
            ] {
                ws.send(Message::Text(ev.to_string().into())).await.unwrap();
            }
            ws.send(Message::Text(
                json!({ "id": cmd["id"], "result": {} }).to_string().into(),
            ))
            .await
            .unwrap();
            // 握手后下发 rel="noopener"（仅 openerFrameId）及未知来源弹窗。
            for ev in [
                json!({
                    "method": "Target.targetCreated",
                    "params": { "targetInfo": {
                        "targetId": "t-noopener", "type": "page",
                        "url": "https://b.test/popup", "openerFrameId": "t-b"
                    }}
                }),
                json!({
                    "method": "Target.targetCreated",
                    "params": { "targetInfo": {
                        "targetId": "t-ext-pop", "type": "page",
                        "url": "https://ext.test/popup", "openerId": "t-unknown"
                    }}
                }),
            ] {
                ws.send(Message::Text(ev.to_string().into())).await.unwrap();
            }
            let _ = done_rx.await;
        });

        manager
            .ensure_monitor(&endpoint)
            .await
            .map_err(|e| e.to_string())?;

        let mut seen = Vec::new();
        while seen.len() < 2 {
            let env = rx.recv().await.map_err(|e| e.to_string())?;
            if let Event::WebTargetsChanged {
                owner_id,
                active_target_id,
            } = env.event
            {
                seen.push((owner_id, active_target_id));
            }
        }
        assert!(seen.contains(&("root-a".into(), Some("t-init-pop".into()))));
        assert!(seen.contains(&("root-b".into(), Some("t-noopener".into()))));

        {
            let owners = manager.tab_owners.lock().await;
            assert_eq!(owners.owner_of("t-init-pop"), Some("root-a"));
            assert_eq!(owners.owner_of("t-noopener"), Some("root-b"));
            assert_eq!(owners.owner_of("t-unknown"), None);
            assert_eq!(owners.owner_of("t-ext-pop"), None);
        }

        let _ = done_tx.send(());
        manager.monitor.lock().await.take();
        browser.await.map_err(|e| e.to_string())?;
        let _ = tokio::fs::remove_dir_all(data).await;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tokio::test]
async fn activate_browser_restores_only_current_owner_and_focus_enforces_ownership()
-> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let browser_url = format!("ws://127.0.0.1:{port}/devtools/browser/lazy-restore");
        let version = json!({ "webSocketDebuggerUrl": browser_url }).to_string();
        let pages: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let opened_urls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let page_methods: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

        let (p_srv, u_srv, m_srv) = (
            Arc::clone(&pages),
            Arc::clone(&opened_urls),
            Arc::clone(&page_methods),
        );
        let server = tokio::spawn(async move {
            let seq = AtomicUsize::new(0);
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        let Ok((mut socket, _)) = accepted else { break };
                        let version = version.clone();
                        let (pages, opened_urls, page_methods) =
                            (Arc::clone(&p_srv), Arc::clone(&u_srv), Arc::clone(&m_srv));
                        let next = seq.fetch_add(1, Ordering::SeqCst) + 1;
                        tokio::spawn(async move {
                            let mut peek = [0u8; 512];
                            let Ok(n) = socket.peek(&mut peek).await else { return };
                            let head = String::from_utf8_lossy(&peek[..n]).into_owned();
                            if head.to_ascii_lowercase().contains("upgrade: websocket") {
                                let is_page = head.contains("/devtools/page/");
                                if let Ok(mut ws) = tokio_tungstenite::accept_async(socket).await {
                                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                                        if let Ok(cmd) = serde_json::from_str::<Value>(&text)
                                            && let Some(id) = cmd.get("id").and_then(Value::as_u64)
                                        {
                                            let method = cmd["method"].as_str().unwrap_or("");
                                            if is_page {
                                                page_methods.lock().await.push(method.to_owned());
                                            }
                                            let res = if method == "Browser.getWindowForTarget" {
                                                json!({"windowId": 7, "bounds": {"windowState": "normal"}})
                                            } else {
                                                json!({})
                                            };
                                            let _ = ws.send(Message::Text(json!({ "id": id, "result": res }).to_string().into())).await;
                                        }
                                    }
                                }
                                return;
                            }
                            let req = read_req(&mut socket).await;
                            let first = req.lines().next().unwrap_or("");
                            let body = if first.starts_with("GET /json/version ") {
                                version
                            } else if first.starts_with("GET /json/list ") {
                                Value::Array(pages.lock().await.clone()).to_string()
                            } else if first.starts_with("PUT /json/new") || first.starts_with("GET /json/new") {
                                let url = first.split_whitespace().nth(1).unwrap_or("").to_owned();
                                opened_urls.lock().await.push(url.clone());
                                let id = format!("t-restored-{next}");
                                let item = json!({
                                    "id": id, "type": "page", "title": "Restored", "url": url,
                                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/{id}"),
                                });
                                pages.lock().await.push(item.clone());
                                item.to_string()
                            } else {
                                "{}".into()
                            };
                            let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                            let _ = socket.write_all(resp.as_bytes()).await;
                        });
                    }
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("mesh-web-lazy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).map_err(|e| e.to_string())?;
        let (tx, _) = broadcast::channel(16);
        let manager = WebPreviewManager::new(dir.clone(), tx);
        {
            let mut owners = manager.tab_owners.lock().await;
            owners.select_browser("ws://127.0.0.1:9999/devtools/browser/old", &[]);
            owners.register("old-a", "root-a", Some("https://a.example/"));
            owners.register("old-b", "root-b", Some("https://b.example/"));
        }

        // 仅激活 root-a：只能恢复 root-a 的历史页，绝不偷偷唤醒 root-b 的旧页面。
        let a_tabs = manager.activate_browser(port, "root-a").await.map_err(|e| e.to_string())?;
        assert_eq!(a_tabs.len(), 1);
        assert_eq!(opened_urls.lock().await.len(), 1);
        assert_eq!(manager.tab_owners.lock().await.pending_restore_for("root-b").len(), 1);

        // focus_browser_tab 拒绝越权会话，对合法会话清理视口覆写、置顶并跳转。
        let tid = a_tabs[0].id.clone();
        assert!(manager.focus_browser_tab(port, &tid, "root-b", None).await.is_err());
        manager
            .focus_browser_tab(
                port,
                &tid,
                "root-a",
                Some(WebCdpNavAction::Goto { url: "https://cn.aliyun.com/".into() }),
            )
            .await
            .map_err(|e| e.to_string())?;
        let methods = page_methods.lock().await.clone();
        assert!(methods.contains(&"Emulation.clearDeviceMetricsOverride".to_owned()));
        assert!(methods.contains(&"Page.bringToFront".to_owned()));
        assert!(methods.contains(&"Page.navigate".to_owned()));

        manager.monitor.lock().await.take();
        let _ = stop_tx.send(());
        let _ = server.await;
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    })
    .await
    .map_err(|_| "测试超时".to_owned())?
}
