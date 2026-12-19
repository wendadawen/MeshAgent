//! 真实 Chrome + `WebCdpProxy` 回环代理链路冒烟测试（发版前手动执行）。
//!
//! 执行方式：
//! `cargo test -p mesh-server --lib web_proxy -- --ignored --nocapture`

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;

use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_browser::launch_isolated_test_browser;
use crate::workspace::web_proxy::WebCdpProxy;

async fn recv_until_id(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    expected_id: i64,
) -> (Value, Vec<Value>) {
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let msg = tokio::time::timeout_at(deadline, ws.next())
            .await
            .expect("等待 CDP 响应超时")
            .expect("CDP WebSocket 提前结束")
            .expect("读取 CDP WebSocket 帧失败");
        let Message::Text(text) = msg else {
            continue;
        };
        let val: Value = serde_json::from_str(&text).expect("解析 CDP JSON 失败");
        if val.get("id").and_then(Value::as_i64) == Some(expected_id)
            && val.get("sessionId").is_none()
        {
            return (val, events);
        }
        events.push(val);
    }
}

async fn fetch_proxy_version(port: u16, token: &str) -> Value {
    let mut sock = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("连接代理 HTTP 失败");
    let req = format!(
        "GET /{token}/json/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    sock.write_all(req.as_bytes()).await.expect("发送请求失败");
    let mut resp = String::new();
    sock.read_to_string(&mut resp).await.expect("读取响应失败");
    assert!(
        resp.starts_with("HTTP/1.1 200"),
        "/json/version 应返回 200: {resp}"
    );
    let (_, body) = resp
        .split_once("\r\n\r\n")
        .expect("HTTP 响应缺少头部与正文分隔");
    serde_json::from_str(body).expect("解析 /json/version JSON 失败")
}

#[tokio::test]
#[ignore = "需要本机安装 Chrome，用于真机验证 WebCdpProxy 浏览器级握手与开页链路"]
async fn real_chrome_cdp_proxy_handshake_and_create_target() {
    let dir = std::env::temp_dir().join(format!("mesh-proxy-smoke-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("创建临时目录失败");
    let (tx, _rx) = broadcast::channel(32);
    let mgr = WebPreviewManager::new(dir.clone(), tx);

    let browser = launch_isolated_test_browser(&dir)
        .await
        .expect("启动隔离测试 Chrome 失败");
    mgr.attach_managed_for_test(browser).await;

    let proxy = WebCdpProxy::start(mgr.clone())
        .await
        .expect("启动 WebCdpProxy 失败");
    let endpoint = proxy.endpoint_for_owner("smoke-owner");
    let parsed: tokio_tungstenite::tungstenite::http::Uri =
        endpoint.parse().expect("解析代理地址失败");
    let pport = parsed.port_u16().expect("缺少代理端口");
    let token = parsed.path().trim_matches('/').to_owned();

    let run_res: Result<(), String> = async {
        let ver_json = fetch_proxy_version(pport, &token).await;
        let ws_url = ver_json
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("缺少 webSocketDebuggerUrl: {ver_json}"))?;
        assert!(
            ws_url.starts_with(&format!("ws://127.0.0.1:{pport}/{token}/devtools/browser/")),
            "代理未重写浏览器级 WS 地址: {ws_url}"
        );

        let (mut ws, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|e| format!("连接代理 WS 失败: {e}"))?;

        // 1. Browser.getVersion
        ws.send(Message::Text(
            json!({"id": 1, "method": "Browser.getVersion", "params": {}})
                .to_string()
                .into(),
        ))
        .await
        .map_err(|e| format!("发送 Browser.getVersion 失败: {e}"))?;
        let (ver_resp, _) = recv_until_id(&mut ws, 1).await;
        let product = ver_resp
            .pointer("/result/product")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("Browser.getVersion 失败: {ver_resp}"))?;
        eprintln!("[web_proxy_smoke] Browser.getVersion product={product}");

        // 2. Target.setAutoAttach (Playwright 握手第一步)
        ws.send(Message::Text(
            json!({
                "id": 2,
                "method": "Target.setAutoAttach",
                "params": {"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}
            })
            .to_string()
            .into(),
        ))
        .await
        .map_err(|e| format!("发送 Target.setAutoAttach 失败: {e}"))?;
        let (attach_resp, _) = recv_until_id(&mut ws, 2).await;
        if attach_resp.get("error").is_some() {
            return Err(format!("Target.setAutoAttach 失败: {attach_resp}"));
        }

        // 3. 无参 Target.getTargetInfo (Playwright connectOverCDP 握手第二步)
        ws.send(Message::Text(
            json!({"id": 3, "method": "Target.getTargetInfo"})
                .to_string()
                .into(),
        ))
        .await
        .map_err(|e| format!("发送 Target.getTargetInfo 失败: {e}"))?;
        let (info_resp, _) = recv_until_id(&mut ws, 3).await;
        let target_type = info_resp
            .pointer("/result/targetInfo/type")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("Target.getTargetInfo 失败: {info_resp}"))?;
        eprintln!("[web_proxy_smoke] Target.getTargetInfo type={target_type}");
        assert_eq!(target_type, "browser");

        // 4. Target.createTarget
        ws.send(Message::Text(
            json!({"id": 4, "method": "Target.createTarget", "params": {"url": "about:blank"}})
                .to_string()
                .into(),
        ))
        .await
        .map_err(|e| format!("发送 Target.createTarget 失败: {e}"))?;
        let (create_resp, create_events) = recv_until_id(&mut ws, 4).await;
        let created_tid = create_resp
            .pointer("/result/targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("Target.createTarget 失败: {create_resp}"))?
            .to_owned();
        eprintln!(
            "[web_proxy_smoke] Target.createTarget targetId={created_tid} events_before_reply={}",
            create_events.len()
        );
        for ev in &create_events {
            eprintln!("[web_proxy_smoke]   event: {ev}");
        }
        assert!(
            mgr.is_target_strictly_owned_by(&created_tid, "smoke-owner"),
            "新建标签页应立即归属 smoke-owner"
        );
        let page_sid = create_events
            .iter()
            .find(|ev| {
                ev.get("method").and_then(Value::as_str) == Some("Target.attachedToTarget")
                    && ev
                        .pointer("/params/targetInfo/targetId")
                        .and_then(Value::as_str)
                        == Some(created_tid.as_str())
            })
            .and_then(|ev| ev.pointer("/params/sessionId").and_then(Value::as_str))
            .ok_or_else(|| format!("未在 createTarget 响应前收到新建页的 Target.attachedToTarget: {create_events:?}"))?
            .to_owned();
        eprintln!("[web_proxy_smoke] 新建页 flattened sessionId={page_sid}");

        // 5. 经 flattened sessionId 在新建页上执行 Page.enable，验证多路复用页级链路畅通
        ws.send(Message::Text(
            json!({"id": 5, "sessionId": page_sid, "method": "Page.enable", "params": {}})
                .to_string()
                .into(),
        ))
        .await
        .map_err(|e| format!("发送 Page.enable 失败: {e}"))?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let msg = tokio::time::timeout_at(deadline, ws.next())
                .await
                .map_err(|_| "等待 Page.enable 响应超时".to_owned())?
                .ok_or_else(|| "CDP WebSocket 提前结束".to_owned())?
                .map_err(|e| format!("读取 WS 失败: {e}"))?;
            let Message::Text(text) = msg else { continue };
            let val: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            if val.get("id").and_then(Value::as_i64) == Some(5)
                && val.get("sessionId").and_then(Value::as_str) == Some(page_sid.as_str())
            {
                if val.get("error").is_some() {
                    return Err(format!("Page.enable 失败: {val}"));
                }
                break;
            }
        }

        // 6. Target.closeTarget 清理新建标签页
        ws.send(Message::Text(
            json!({"id": 6, "method": "Target.closeTarget", "params": {"targetId": created_tid}})
                .to_string()
                .into(),
        ))
        .await
        .map_err(|e| format!("发送 Target.closeTarget 失败: {e}"))?;
        let (close_resp, _) = recv_until_id(&mut ws, 6).await;
        if close_resp.get("error").is_some() {
            return Err(format!("Target.closeTarget 失败: {close_resp}"));
        }

        let _ = ws.close(None).await;
        Ok(())
    }
    .await;

    proxy.cleanup_all_tokens();
    proxy.shutdown_handle().notify_waiters();
    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(&dir);

    if let Err(err) = run_res {
        panic!("{err}");
    }
}
