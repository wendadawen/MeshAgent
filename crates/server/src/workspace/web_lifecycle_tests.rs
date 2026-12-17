//! 单浏览器真源、实时关闭同步、零标签自动退出与空闲自动回收单元测试。

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mesh_protocol::Event;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify, broadcast};
use tokio_tungstenite::tungstenite::Message;

use super::*;
use crate::workspace::web_browser::ManagedBrowser;

async fn read_http_head(socket: &mut tokio::net::TcpStream) -> String {
    let mut buf = [0u8; 2048];
    let n = socket.read(&mut buf).await.unwrap_or(0);
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

async fn write_json(socket: &mut tokio::net::TcpStream, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(resp.as_bytes()).await;
}

/// 构造一个带真实可控子进程与模拟 CDP HTTP/WS 端口的托管浏览器夹具。
async fn mock_managed_browser(
    pages: Arc<Mutex<Vec<serde_json::Value>>>,
    ws_event_rx: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<String>>>>,
) -> (ManagedBrowser, u16, Arc<Notify>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let close_notified = Arc::new(Notify::new());
    let close_flag = Arc::clone(&close_notified);

    let child = tokio::process::Command::new("sleep")
        .arg("60")
        .kill_on_drop(true)
        .spawn()
        .expect("spawn dummy browser child");
    let browser = ManagedBrowser::for_test(port, true, child);

    let pages_srv = Arc::clone(&pages);
    tokio::spawn(async move {
        let mut next_id = 10_u32;
        while let Ok((mut socket, _)) = listener.accept().await {
            let pages_conn = Arc::clone(&pages_srv);
            let close_conn = Arc::clone(&close_flag);
            let rx_slot = Arc::clone(&ws_event_rx);
            tokio::spawn(async move {
                let mut peek = [0u8; 512];
                let n = socket.peek(&mut peek).await.unwrap_or(0);
                let head_str = String::from_utf8_lossy(&peek[..n]).into_owned();
                let first_line = head_str.lines().next().unwrap_or("");
                if head_str.to_ascii_lowercase().contains("upgrade: websocket") {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(socket).await else {
                        return;
                    };
                    let mut push_rx = rx_slot.lock().await.take();
                    loop {
                        tokio::select! {
                            incoming = ws.next() => match incoming {
                                Some(Ok(Message::Text(text))) => {
                                    let val: Value = serde_json::from_str(&text).unwrap_or_default();
                                    let id = val.get("id").and_then(Value::as_u64).unwrap_or(1);
                                    match val.get("method").and_then(Value::as_str) {
                                        Some("Target.setDiscoverTargets") => {
                                            let snapshot = pages_conn.lock().await.clone();
                                            for p in snapshot {
                                                let tid = p.get("id").and_then(Value::as_str).unwrap_or("");
                                                let url = p.get("url").and_then(Value::as_str).unwrap_or("about:blank");
                                                let evt = json!({
                                                    "method": "Target.targetCreated",
                                                    "params": { "targetInfo": { "targetId": tid, "type": "page", "url": url } }
                                                });
                                                let _ = ws.send(Message::Text(evt.to_string().into())).await;
                                            }
                                            let _ = ws.send(Message::Text(json!({"id": id, "result": {}}).to_string().into())).await;
                                        }
                                        Some("Browser.close") => {
                                            close_conn.notify_waiters();
                                            let _ = ws.send(Message::Text(json!({"id": id, "result": {}}).to_string().into())).await;
                                            break;
                                        }
                                        _ => {
                                            let _ = ws.send(Message::Text(json!({"id": id, "result": {}}).to_string().into())).await;
                                        }
                                    }
                                }
                                _ => break,
                            },
                            ev = async {
                                match push_rx.as_mut() {
                                    Some(rx) => rx.recv().await,
                                    None => std::future::pending().await,
                                }
                            } => match ev {
                                Some(text) => {
                                    if ws.send(Message::Text(text.into())).await.is_err() {
                                        break;
                                    }
                                }
                                None => break,
                            }
                        }
                    }
                    return;
                }
                let _ = read_http_head(&mut socket).await;
                if first_line.contains("/json/version") {
                    let body = json!({
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/mock-b1")
                    })
                    .to_string();
                    write_json(&mut socket, &body).await;
                } else if first_line.contains("/json/list") {
                    let body = Value::Array(pages_conn.lock().await.clone()).to_string();
                    write_json(&mut socket, &body).await;
                } else if first_line.contains("/json/new") {
                    next_id += 1;
                    let tid = format!("t-{next_id}");
                    let item = json!({
                        "id": tid,
                        "type": "page",
                        "title": "New",
                        "url": "about:blank",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/{tid}")
                    });
                    pages_conn.lock().await.push(item.clone());
                    write_json(&mut socket, &item.to_string()).await;
                } else if let Some(rest) = first_line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|p| p.strip_prefix("/json/close/"))
                {
                    pages_conn
                        .lock()
                        .await
                        .retain(|p| p.get("id").and_then(Value::as_str) != Some(rest));
                    write_json(&mut socket, "\"Target is closing\"").await;
                }
            });
        }
    });

    (browser, port, close_notified)
}

#[tokio::test]
async fn new_removes_legacy_web_tabs_json_and_status_never_spawns_chrome() {
    let dir = std::env::temp_dir().join(format!("mesh-web-clean-{}", uuid::Uuid::new_v4()));
    let runtime = dir.join("runtime");
    std::fs::create_dir_all(&runtime).expect("mkdir");
    let legacy = runtime.join("web-tabs.json");
    std::fs::write(
        &legacy,
        r#"{"tabs":{"old":{"owner_id":"s1","url":"https://a.com"}}}"#,
    )
    .expect("write legacy");

    let (tx, _) = broadcast::channel(8);
    let mgr = WebPreviewManager::new(dir.clone(), tx);
    assert!(!legacy.exists(), "启动时应自动清除旧版 web-tabs.json");

    let status = mgr.browser_status().await;
    assert_eq!(status.port, 0);
    assert!(status.targets.is_empty());
    assert!(!dir.join("browser-profile").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn target_destroyed_syncs_clients_and_auto_shuts_down_empty_browser() {
    let dir = std::env::temp_dir().join(format!("mesh-web-zero-{}", uuid::Uuid::new_v4()));
    let (tx, mut rx) = broadcast::channel(16);
    let mgr = WebPreviewManager::new(dir.clone(), tx);
    mgr.set_auto_shutdown_delays_for_test(120, 60_000);

    let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let pages = Arc::new(Mutex::new(vec![json!({
        "id": "t-1",
        "type": "page",
        "title": "Aliyun",
        "url": "https://dns.console.aliyun.com",
        "webSocketDebuggerUrl": "ws://127.0.0.1:1/devtools/page/t-1"
    })]));
    let (browser, port, close_notified) =
        mock_managed_browser(Arc::clone(&pages), Arc::new(Mutex::new(Some(ev_rx)))).await;
    pages.lock().await[0]["webSocketDebuggerUrl"] =
        Value::String(format!("ws://127.0.0.1:{port}/devtools/page/t-1"));
    mgr.attach_managed_for_test(browser).await;

    let info = mgr.ensure_browser().await.expect("ensure");
    assert_eq!(info.targets.len(), 1);
    assert_eq!(info.targets[0].id, "t-1");

    // 模拟用户在真实 Chrome 窗口里直接关闭最后一个标签页。
    pages.lock().await.clear();
    ev_tx
        .send(
            json!({
                "method": "Target.targetDestroyed",
                "params": { "targetId": "t-1" }
            })
            .to_string(),
        )
        .expect("send destroy");

    // 应立即收到前端同步广播。
    let env = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("broadcast timeout")
        .expect("recv");
    assert!(matches!(
        env.event,
        Event::WebTargetsChanged {
            ref owner_id,
            active_target_id: None
        } if owner_id.is_empty()
    ));

    // 宽限期过后自动发送 Browser.close 并优雅退出浏览器。
    tokio::time::timeout(Duration::from_secs(3), close_notified.notified())
        .await
        .expect("zero-tab auto shutdown should call Browser.close");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if mgr.browser_status().await.port == 0 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "浏览器状态未清空");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn idle_timeout_shuts_down_browser_cleanly() {
    let dir = std::env::temp_dir().join(format!("mesh-web-idle-{}", uuid::Uuid::new_v4()));
    let (tx, _) = broadcast::channel(16);
    let mgr = WebPreviewManager::new(dir.clone(), tx);
    mgr.set_auto_shutdown_delays_for_test(60_000, 150);

    let (_ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let pages = Arc::new(Mutex::new(vec![json!({
        "id": "t-idle",
        "type": "page",
        "title": "Docs",
        "url": "https://example.com",
        "webSocketDebuggerUrl": "ws://127.0.0.1:1/devtools/page/t-idle"
    })]));
    let (browser, port, close_notified) =
        mock_managed_browser(Arc::clone(&pages), Arc::new(Mutex::new(Some(ev_rx)))).await;
    pages.lock().await[0]["webSocketDebuggerUrl"] =
        Value::String(format!("ws://127.0.0.1:{port}/devtools/page/t-idle"));
    mgr.attach_managed_for_test(browser).await;

    let info = mgr.ensure_browser().await.expect("ensure");
    assert_eq!(info.targets.len(), 1);

    tokio::time::timeout(Duration::from_secs(3), close_notified.notified())
        .await
        .expect("idle auto shutdown should call Browser.close");
    let _ = std::fs::remove_dir_all(&dir);
}
