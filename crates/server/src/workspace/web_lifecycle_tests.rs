//! 单浏览器真源、实时关闭同步、零标签自动退出与空闲自动回收单元测试。

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mesh_protocol::Event;
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, broadcast};
use tokio_tungstenite::tungstenite::Message;

use super::*;
use crate::workspace::web_browser::ManagedBrowser;
use crate::workspace::web_test_support::{mock_cdp_server, write_json};

struct MockBrowser {
    browser: ManagedBrowser,
    port: u16,
    close_notified: Arc<Notify>,
    tab_closed_rx: tokio::sync::mpsc::UnboundedReceiver<String>,
}

/// 构造一个带真实可控子进程与模拟 CDP HTTP/WS 端口的托管浏览器夹具。
async fn mock_managed_browser(
    pages: Arc<Mutex<Vec<serde_json::Value>>>,
    ws_event_rx: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<String>>>>,
) -> MockBrowser {
    let close_notified = Arc::new(Notify::new());
    let close_flag = Arc::clone(&close_notified);
    let (tab_closed_tx, tab_closed_rx) = tokio::sync::mpsc::unbounded_channel();
    let pages_ws = Arc::clone(&pages);
    let pages_http = Arc::clone(&pages);
    let next_id = Arc::new(std::sync::atomic::AtomicU32::new(10));

    let (browser, port) = mock_cdp_server(
        move |mut ws, _port| {
            let pages_conn = Arc::clone(&pages_ws);
            let close_conn = Arc::clone(&close_flag);
            let rx_slot = Arc::clone(&ws_event_rx);
            async move {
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
                                        close_conn.notify_one();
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
            }
        },
        move |mut socket, first_line, port| {
            let pages_conn = Arc::clone(&pages_http);
            let next_id = Arc::clone(&next_id);
            let closed_tx = tab_closed_tx.clone();
            async move {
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
                    let tid = format!("t-{}", next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1);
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
                    let _ = closed_tx.send(rest.to_owned());
                    write_json(&mut socket, "\"Target is closing\"").await;
                }
            }
        },
    )
    .await;

    MockBrowser {
        browser,
        port,
        close_notified,
        tab_closed_rx,
    }
}

#[tokio::test]
async fn browser_status_when_stopped_never_spawns_chrome() {
    let dir = std::env::temp_dir().join(format!("mesh-web-clean-{}", uuid::Uuid::new_v4()));
    let (tx, _) = broadcast::channel(8);
    let mgr = WebPreviewManager::new(dir.clone(), tx);

    let status = mgr.browser_status().await.expect("browser_status");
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
        "title": "Example",
        "url": "https://example.com",
        "webSocketDebuggerUrl": "ws://127.0.0.1:1/devtools/page/t-1"
    })]));
    let MockBrowser {
        browser,
        port,
        close_notified,
        ..
    } = mock_managed_browser(Arc::clone(&pages), Arc::new(Mutex::new(Some(ev_rx)))).await;
    pages.lock().await[0]["webSocketDebuggerUrl"] =
        Value::String(format!("ws://127.0.0.1:{port}/devtools/page/t-1"));
    mgr.attach_managed_for_test(browser).await;
    mgr.record_ai_tab_owner("t-1", "sess-a");
    let _ = rx.try_recv();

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

    // 应立即向原归属会话定向推送同步广播。
    let env = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("broadcast timeout")
        .expect("recv");
    assert!(matches!(
        env.event,
        Event::WebTargetsChanged {
            ref owner_id,
            active_target_id: None
        } if owner_id == "sess-a"
    ));

    // 宽限期过后自动发送 Browser.close，优雅退出后广播清空事件并重置端口为 0。
    tokio::time::timeout(Duration::from_secs(3), close_notified.notified())
        .await
        .expect("zero-tab auto shutdown should call Browser.close");

    let shutdown_env = tokio::time::timeout(Duration::from_secs(6), rx.recv())
        .await
        .expect("shutdown broadcast timeout")
        .expect("shutdown recv");
    assert!(matches!(
        shutdown_env.event,
        Event::WebTargetsChanged {
            ref owner_id,
            active_target_id: None
        } if owner_id.is_empty()
    ));
    assert_eq!(mgr.browser_status().await.expect("status").port, 0);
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
    let MockBrowser {
        browser,
        port,
        close_notified,
        ..
    } = mock_managed_browser(Arc::clone(&pages), Arc::new(Mutex::new(Some(ev_rx)))).await;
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

#[tokio::test]
async fn owner_filtered_status_and_ensure_isolate_tabs_and_recovery_uses_instance_port() {
    let dir = std::env::temp_dir().join(format!("mesh-web-owner-{}", uuid::Uuid::new_v4()));
    // 将 data_dir 占位为普通文件，确保单测绝不拉起宿主机真实 Chrome 重进程。
    std::fs::write(&dir, b"unit-test-no-real-chrome").expect("write sentinel");
    let (tx, _) = broadcast::channel(16);
    let mgr = WebPreviewManager::new(dir.clone(), tx);

    let (_ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let pages = Arc::new(Mutex::new(vec![
        json!({
            "id": "t-a",
            "type": "page",
            "title": "Secret A",
            "url": "https://a.internal/secret",
            "webSocketDebuggerUrl": "ws://127.0.0.1:1/devtools/page/t-a"
        }),
        json!({
            "id": "t-shared",
            "type": "page",
            "title": "Blank",
            "url": "about:blank",
            "webSocketDebuggerUrl": "ws://127.0.0.1:1/devtools/page/t-shared"
        }),
    ]));
    let MockBrowser {
        browser,
        port,
        close_notified,
        ..
    } = mock_managed_browser(Arc::clone(&pages), Arc::new(Mutex::new(Some(ev_rx)))).await;
    for item in pages.lock().await.iter_mut() {
        let tid = item["id"].as_str().unwrap_or("").to_owned();
        item["webSocketDebuggerUrl"] =
            Value::String(format!("ws://127.0.0.1:{port}/devtools/page/{tid}"));
    }
    mgr.attach_managed_for_test(browser).await;
    mgr.record_ai_tab_owner("t-a", "sess-a");

    // 1) ensure_browser_for_owner、browser_status_for_owner 与 cdp_targets_for_owner 严格按会话归属隔离，绝不泄露无主冷启动空白页。
    let for_b = mgr
        .ensure_browser_for_owner("sess-b")
        .await
        .expect("ensure b");
    assert_eq!(for_b.port, port);
    assert!(
        for_b.targets.is_empty(),
        "未主动开页的会话不得看到冷启动空白页或他会话标签: {:?}",
        for_b.targets
    );
    assert!(
        mgr.cdp_targets_for_owner(port, "sess-b")
            .await
            .expect("targets b")
            .is_empty()
    );

    let status_none = mgr
        .browser_status_for_owner(None)
        .await
        .expect("status none");
    assert_eq!(status_none.port, port);
    assert!(status_none.targets.is_empty());

    let for_a = mgr
        .browser_status_for_owner(Some("sess-a"))
        .await
        .expect("status a");
    assert_eq!(for_a.targets.len(), 1);
    assert_eq!(for_a.targets[0].id, "t-a");

    // 2) 即使 last_port 处于未激活 0 态，recover_unhealthy_browser 仍直接核对 browser 实例端口并关停故障实例。
    mgr.last_port.store(0, Ordering::Relaxed);
    pages.lock().await.clear();
    mgr.recover_unhealthy_browser(port, "t-a").await;
    tokio::time::timeout(Duration::from_secs(3), close_notified.notified())
        .await
        .expect("recovery must inspect browser.port directly even when last_port == 0");

    // 3) activate_fresh_browser 激活失败时必须摘下并关停刚拉起的实例，不留僵尸子进程或残留端口。
    let broken_close = Arc::new(Notify::new());
    let broken_close_ws = Arc::clone(&broken_close);
    let (broken_browser, _broken_port) = mock_cdp_server(
        move |mut ws, _p| {
            let notify = Arc::clone(&broken_close_ws);
            async move {
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let val: Value = serde_json::from_str(&text).unwrap_or_default();
                    let id = val.get("id").and_then(Value::as_u64).unwrap_or(1);
                    if val.get("method").and_then(Value::as_str) == Some("Browser.close") {
                        notify.notify_one();
                        let _ = ws
                            .send(Message::Text(
                                json!({"id": id, "result": {}}).to_string().into(),
                            ))
                            .await;
                        break;
                    }
                }
            }
        },
        move |mut socket, first_line, p| async move {
            if first_line.contains("/json/version") {
                let body = json!({
                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{p}/devtools/browser/broken")
                })
                .to_string();
                write_json(&mut socket, &body).await;
            }
            // /json/list 直接断开不返回合法 JSON，模拟激活阶段失败。
        },
    )
    .await;
    let guard = mgr.browser.lock().await;
    let res = mgr.activate_fresh_browser(guard, broken_browser).await;
    assert!(res.is_err(), "损坏的 /json/list 应导致激活失败");
    tokio::time::timeout(Duration::from_secs(3), broken_close.notified())
        .await
        .expect("activate_fresh_browser 失败时必须关停新拉起的浏览器");
    assert!(mgr.browser.lock().await.is_none());
    assert_eq!(mgr.last_port.load(Ordering::Relaxed), 0);

    mgr.shutdown_all().await;
    let _ = std::fs::remove_file(&dir);
}

#[tokio::test]
async fn boot_blank_stays_hidden_is_reaped_on_ai_tab_and_triggers_zero_tab_shutdown_when_alone() {
    let dir = std::env::temp_dir().join(format!("mesh-web-boot-{}", uuid::Uuid::new_v4()));
    let (tx, mut rx) = broadcast::channel(32);
    let mgr = WebPreviewManager::new(dir.clone(), tx);
    mgr.set_auto_shutdown_delays_for_test(120, 60_000);

    // 1) 仅有未认领的冷启动 about:blank 时，对任何会话均不可见，且宽限期后仍会自动退出浏览器。
    let (_ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let pages = Arc::new(Mutex::new(vec![json!({
        "id": "t-boot",
        "type": "page",
        "title": "about:blank",
        "url": "about:blank",
        "webSocketDebuggerUrl": "ws://127.0.0.1:1/devtools/page/t-boot"
    })]));
    let MockBrowser {
        browser,
        port,
        close_notified,
        ..
    } = mock_managed_browser(Arc::clone(&pages), Arc::new(Mutex::new(Some(ev_rx)))).await;
    pages.lock().await[0]["webSocketDebuggerUrl"] =
        Value::String(format!("ws://127.0.0.1:{port}/devtools/page/t-boot"));
    mgr.attach_managed_for_test(browser).await;

    let info = mgr
        .ensure_browser_for_owner("sess-a")
        .await
        .expect("ensure");
    assert!(info.targets.is_empty());
    assert!(
        mgr.cdp_targets_for_owner(port, "sess-b")
            .await
            .expect("targets b")
            .is_empty()
    );
    tokio::time::timeout(Duration::from_secs(3), close_notified.notified())
        .await
        .expect("仅剩未认领冷启动空白页时必须触发零标签自动退出");

    // 2) AI 在 sess-a 新建真实页后：定向通知 sess-a、静默回收 t-boot，其他会话始终 0 标签。
    mgr.set_auto_shutdown_delays_for_test(60_000, 60_000);
    let (ev_tx2, ev_rx2) = tokio::sync::mpsc::unbounded_channel();
    let pages2 = Arc::new(Mutex::new(vec![json!({
        "id": "t-boot-2",
        "type": "page",
        "title": "about:blank",
        "url": "about:blank",
        "webSocketDebuggerUrl": "ws://127.0.0.1:1/devtools/page/t-boot-2"
    })]));
    let MockBrowser {
        browser: browser2,
        port: port2,
        mut tab_closed_rx,
        ..
    } = mock_managed_browser(Arc::clone(&pages2), Arc::new(Mutex::new(Some(ev_rx2)))).await;
    pages2.lock().await[0]["webSocketDebuggerUrl"] =
        Value::String(format!("ws://127.0.0.1:{port2}/devtools/page/t-boot-2"));
    mgr.attach_managed_for_test(browser2).await;
    mgr.ensure_browser_for_owner("sess-a")
        .await
        .expect("ensure2");
    while rx.try_recv().is_ok() {}

    pages2.lock().await.push(json!({
        "id": "t-ai",
        "type": "page",
        "title": "Docs",
        "url": "https://docs.example.com",
        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port2}/devtools/page/t-ai")
    }));
    mgr.record_ai_tab_owner("t-ai", "sess-a");

    let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("ai event timeout")
        .expect("recv");
    assert!(matches!(
        ev.event,
        Event::WebTargetsChanged {
            ref owner_id,
            active_target_id: Some(ref tid),
        } if owner_id == "sess-a" && tid == "t-ai"
    ));

    // 等待后台静默回收 t-boot-2 完成（事件通道驱动，零固定 sleep）。
    let closed_boot = tokio::time::timeout(Duration::from_secs(2), tab_closed_rx.recv())
        .await
        .expect("AI 创建真页后必须自动清理冷启动空白页 t-boot-2")
        .expect("closed_rx");
    assert_eq!(closed_boot, "t-boot-2");
    assert!(
        !pages2
            .lock()
            .await
            .iter()
            .any(|p| p.get("id").and_then(Value::as_str) == Some("t-boot-2"))
    );

    assert_eq!(
        mgr.cdp_targets_for_owner(port2, "sess-a")
            .await
            .expect("a")
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        vec!["t-ai"]
    );
    assert!(
        mgr.cdp_targets_for_owner(port2, "sess-b")
            .await
            .expect("b")
            .is_empty()
    );

    // 3) 无归属探活页不广播；openerId 弹窗继承父页归属并仅通知父会话。
    ev_tx2
        .send(
            json!({
                "method": "Target.targetCreated",
                "params": { "targetInfo": { "targetId": "t-probe", "type": "page", "url": "about:blank" } }
            })
            .to_string(),
        )
        .expect("probe");
    ev_tx2
        .send(
            json!({
                "method": "Target.targetCreated",
                "params": { "targetInfo": { "targetId": "t-popup", "type": "page", "url": "https://popup.example.com", "openerId": "t-ai" } }
            })
            .to_string(),
        )
        .expect("popup");
    let popup_ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("popup ev")
        .expect("recv");
    assert!(matches!(
        popup_ev.event,
        Event::WebTargetsChanged {
            ref owner_id,
            active_target_id: Some(ref tid),
        } if owner_id == "sess-a" && tid == "t-popup"
    ));

    // 4) sess-b 建页后，sess-a 点一键关闭只清 sess-a 标签，不误杀共享浏览器；sess-b 归档时真实关闭其 Chrome 标签。
    let b_tab = mgr
        .cdp_new_tab_for_session(port2, None, "sess-b")
        .await
        .expect("b new tab");
    mgr.close_browser_for_owner("sess-a")
        .await
        .expect("close sess-a tabs only");
    assert!(
        mgr.cdp_targets_for_owner(port2, "sess-a")
            .await
            .expect("a after close")
            .is_empty()
    );
    assert_eq!(
        mgr.cdp_targets_for_owner(port2, "sess-b")
            .await
            .expect("b stays alive")
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        vec![b_tab.id.as_str()]
    );

    mgr.detach_for_session("sess-b").await;
    assert!(
        !pages2
            .lock()
            .await
            .iter()
            .any(|p| p.get("id").and_then(Value::as_str) == Some(b_tab.id.as_str())),
        "归档会话时必须真实关闭其在 Chrome 中的标签，避免遗留无主标签"
    );

    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}
