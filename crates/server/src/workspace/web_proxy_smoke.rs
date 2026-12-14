//! 真机 Chrome + 真 `@playwright/mcp` 端到端冒烟验证（需本机安装 Chrome 与 npx，CI 默认 ignore）。

use std::process::Stdio;
use std::time::Duration;

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use mesh_protocol::{Event, WebCdpInputEvent, WebCdpNavAction};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;

use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_browser::launch_isolated_test_browser;
use crate::workspace::web_cdp::CdpViewport;
use crate::workspace::web_proxy::WebCdpProxy;

fn webp_size(data: &[u8]) -> Option<(u32, u32)> {
    if data.get(..4)? != b"RIFF" || data.get(8..12)? != b"WEBP" {
        return None;
    }
    let bytes = data.get(20..)?;
    let le = |i| Some(u16::from_le_bytes(bytes.get(i..i + 2)?.try_into().ok()?) as u32);
    match data.get(12..16)? {
        b"VP8 " if bytes.get(3..6)? == [0x9d, 1, 0x2a] => Some((le(6)? & 0x3fff, le(8)? & 0x3fff)),
        b"VP8L" if bytes.first()? == &0x2f => {
            let bits = u32::from_le_bytes(bytes.get(1..5)?.try_into().ok()?);
            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        b"VP8X" => Some((
            1 + le(4)? + (u32::from(*bytes.get(6)?) << 16),
            1 + le(7)? + (u32::from(*bytes.get(9)?) << 16),
        )),
        _ => None,
    }
}

async fn wait_in_tab(ws_url: &str, condition: &str) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(4), async {
        let expr = format!("new Promise(resolve => {{ function check() {{ if ({condition}) resolve(true); else requestAnimationFrame(check); }} check(); }})");
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|e| e.to_string())?;
        let req = json!({
            "id": 1,
            "method": "Runtime.evaluate",
            "params": { "expression": expr, "returnByValue": true, "awaitPromise": true }
        });
        ws.send(Message::Text(req.to_string().into()))
            .await
            .map_err(|e| e.to_string())?;
        while let Some(Ok(Message::Text(t))) = ws.next().await {
            if let Ok(v) = serde_json::from_str::<Value>(&t)
                && v.get("id").and_then(Value::as_u64) == Some(1)
            {
                return if v.pointer("/result/result/value") == Some(&Value::Bool(true)) {
                    Ok(())
                } else {
                    Err(v.to_string())
                };
            }
        }
        Err("Runtime.evaluate 未返回结果".into())
    })
    .await
    .map_err(|_| format!("等待页面条件超时: {condition}"))?
}

async fn send_rpc(stdin: &mut tokio::process::ChildStdin, val: Value) -> Result<(), String> {
    let mut s = val.to_string();
    s.push('\n');
    stdin
        .write_all(s.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stdin.flush().await.map_err(|e| e.to_string())
}

async fn read_id(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    want: u64,
) -> Result<Value, String> {
    tokio::time::timeout(Duration::from_secs(15), async {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && v.get("id").and_then(Value::as_u64) == Some(want)
            {
                return Ok::<Value, String>(v);
            }
        }
        Err("playwright-mcp 提前关闭".into())
    })
    .await
    .map_err(|_| format!("等待 playwright-mcp 响应 #{want} 超时"))?
}

#[tokio::test]
#[ignore = "需要本机安装 Chrome 与 playwright-mcp，用于真机端到端验收"]
async fn real_chrome_background_click_scroll_and_playwright_proxy_isolation() -> Result<(), String>
{
    let tmp = std::env::temp_dir().join(format!("mesh-web-e2e-{}", uuid::Uuid::new_v4()));
    let (tx, mut rx) = broadcast::channel(128);
    let web = WebPreviewManager::new(tmp.clone(), tx);
    let browser = launch_isolated_test_browser(&tmp)
        .await
        .map_err(|e| e.to_string())?;
    let port = browser.port;
    web.attach_managed_for_test(browser).await;
    let proxy = WebCdpProxy::start(web.clone())
        .await
        .map_err(|e| e.to_string())?;

    // 1. 两个根会话各拿专属标签；root-b 后建会成为前台，把 root-a 推入后台
    let info_a = web
        .ensure_browser("root-a")
        .await
        .map_err(|e| e.to_string())?;
    let tab_a = info_a.targets.first().ok_or("root-a 缺少初始标签")?.clone();
    let info_b = web
        .ensure_browser("root-b")
        .await
        .map_err(|e| e.to_string())?;
    let tab_b = info_b.targets.first().ok_or("root-b 缺少初始标签")?.clone();
    assert_ne!(tab_a.id, tab_b.id);

    // 启动本地测试页面 HTTP 服务（严格走标准 http://127.0.0.1 导航校验）
    let page_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let page_port = page_listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .port();
    tokio::spawn(async move {
        let body = "<!doctype html><meta name=viewport content='width=device-width,initial-scale=1'><title>SmokePage</title><body style='margin:0;height:3000px;background:linear-gradient(red,blue)'><button id=b style='position:fixed;top:40px;left:40px;width:200px;height:80px' onclick='this.dataset.clicked=String((+(this.dataset.clicked||0))+1)'>GO</button><div id=txt style='position:fixed;top:140px;left:20px;font:18px/1.4 monospace;color:#fff'>Hello MeshAgent Copyable</div><input id=inp value='MeshAgent123' style='position:fixed;top:200px;left:20px;width:240px;height:36px' /></body>";
        while let Ok((mut s, _)) = page_listener.accept().await {
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes()).await;
        }
    });

    // 2. 附着处于后台的 tab_a，验证 Page.bringToFront + 2x WebP 帧 + 点击 + 滚动全真链路
    let vp = CdpViewport::from_request(420, 760, Some(2), Some(true));
    let frames = web.web_frames(uuid::Uuid::nil()).await;
    web.cdp_attach(
        uuid::Uuid::nil(),
        "root-a",
        "root-a",
        "stream-a",
        &tab_a.ws_url,
        vp,
    )
    .await
    .map_err(|e| e.to_string())?;
    web.cdp_navigate(
        "stream-a",
        WebCdpNavAction::Goto {
            url: format!("http://127.0.0.1:{page_port}/"),
        },
    )
    .await
    .map_err(|e| e.to_string())?;

    // 仅校验导航完成后对应页面的截图，不能把初始空白页或实时 JPEG 当作精修帧。
    let size = tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if let Event::WebScreencastFrame {
                tab_id,
                image_base64,
                target_url,
                ..
            } = frames.recv().await.event
                && tab_id == "stream-a"
                && target_url == format!("http://127.0.0.1:{page_port}/")
                && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(image_base64)
                && let Some(size) = webp_size(&bytes)
            {
                return size;
            }
        }
    })
    .await
    .map_err(|_| "等待 2x WebP 画面帧超时".to_owned())?;
    assert_eq!(size, (840, 1520));

    // 执行真实点击与滚轮事件
    web.cdp_input(
        "stream-a",
        WebCdpInputEvent::Click {
            x: 100,
            y: 70,
            button: "left".into(),
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    web.cdp_input(
        "stream-a",
        WebCdpInputEvent::Wheel {
            x: 200,
            y: 300,
            delta_x: 0,
            delta_y: 420,
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    wait_in_tab(
        &tab_a.ws_url,
        "document.getElementById('b')?.dataset.clicked === '1' && window.scrollY >= 300",
    )
    .await?;

    // 验证真实拖拽划选文本 + 选区/全文提取 + Cmd+A 全选输入框
    for ev in [
        WebCdpInputEvent::MouseDown {
            x: 20,
            y: 152,
            button: "left".into(),
            click_count: 1,
        },
        WebCdpInputEvent::MouseMove {
            x: 120,
            y: 152,
            buttons: 1,
        },
        WebCdpInputEvent::MouseMove {
            x: 220,
            y: 152,
            buttons: 1,
        },
        WebCdpInputEvent::MouseUp {
            x: 220,
            y: 152,
            button: "left".into(),
            click_count: 1,
        },
    ] {
        web.cdp_input("stream-a", ev)
            .await
            .map_err(|e| e.to_string())?;
    }
    wait_in_tab(
        &tab_a.ws_url,
        "window.getSelection().toString().includes('MeshAgent')",
    )
    .await?;
    let dragged = web
        .cdp_extract_selection("stream-a")
        .await
        .map_err(|e| e.to_string())?;
    assert!(
        dragged.contains("MeshAgent"),
        "真实拖拽选区提取失败，实际={dragged:?}"
    );

    // 聚焦输入框并发送 Cmd+A (modifiers=4)，验证原生编辑快捷键选区提取
    for ev in [
        WebCdpInputEvent::MouseDown {
            x: 80,
            y: 218,
            button: "left".into(),
            click_count: 1,
        },
        WebCdpInputEvent::MouseUp {
            x: 80,
            y: 218,
            button: "left".into(),
            click_count: 1,
        },
        WebCdpInputEvent::Shortcut {
            key: "a".into(),
            modifiers: 4,
        },
    ] {
        web.cdp_input("stream-a", ev)
            .await
            .map_err(|e| e.to_string())?;
    }
    wait_in_tab(&tab_a.ws_url, "document.activeElement.id === 'inp' && inp.selectionStart === 0 && inp.selectionEnd === inp.value.length").await?;
    let selected_input = web
        .cdp_extract_selection("stream-a")
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(
        selected_input, "MeshAgent123",
        "Cmd+A 全选输入框后提取选区不匹配"
    );

    web.cdp_detach("stream-a").await;

    // 3. 用真实 @playwright/mcp 连接 root-a 的薄 CDP 代理：验证完全看不到 root-b 且新开页实时广播事件
    let endpoint_a = proxy.endpoint_for_owner("root-a");
    let pw_out_dir = tmp.join("pw-out");
    let pw_out_str = pw_out_dir.to_string_lossy().into_owned();
    let npx = if std::path::Path::new("/opt/homebrew/bin/npx").is_file() {
        "/opt/homebrew/bin/npx"
    } else {
        "npx"
    };
    let mut pw = Command::new(npx)
        .args([
            "-y",
            "@playwright/mcp@latest",
            "--cdp-endpoint",
            &endpoint_a,
            "--output-dir",
            &pw_out_str,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("启动 playwright-mcp 失败: {e}"))?;
    let mut pw_in = pw.stdin.take().ok_or("stdin 缺失")?;
    let mut pw_out = BufReader::new(pw.stdout.take().ok_or("stdout 缺失")?).lines();

    send_rpc(
        &mut pw_in,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"smoke","version":"1"}}}),
    )
    .await?;
    let _ = read_id(&mut pw_out, 1).await?;
    send_rpc(
        &mut pw_in,
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await?;

    send_rpc(
        &mut pw_in,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"browser_tabs","arguments":{"action":"list"}}}),
    )
    .await?;
    let list_resp = read_id(&mut pw_out, 2).await?;
    let list_text = list_resp
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        list_text.contains("- 0:"),
        "应列出 root-a 的 1 个标签: {list_text}"
    );
    assert!(
        !list_text.contains("- 1:"),
        "绝不能看到 root-b 的标签: {list_text}"
    );

    // 清空旧事件，验证 Agent 新开页 + 导航触发 WebTargetsChanged 且只归属 root-a
    while rx.try_recv().is_ok() {}
    send_rpc(
        &mut pw_in,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"browser_tabs","arguments":{"action":"new"}}}),
    )
    .await?;
    let _ = read_id(&mut pw_out, 3).await?;
    send_rpc(
        &mut pw_in,
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"browser_navigate","arguments":{"url":"data:text/html,<title>AgentPageA</title><h1>OK</h1>"}}}),
    )
    .await?;
    let _ = read_id(&mut pw_out, 4).await?;

    tokio::time::timeout(Duration::from_secs(4), async {
        while let Ok(env) = rx.recv().await {
            if matches!(env.event, Event::WebTargetsChanged { owner_id, .. } if owner_id == "root-a") {
                return Ok::<(), String>(());
            }
        }
        Err("标签通知通道已断开".into())
    }).await.map_err(|_| "Agent 新开页未广播 WebTargetsChanged".to_owned())??;

    let a_tabs = web
        .cdp_targets(port, "root-a")
        .await
        .map_err(|e| e.to_string())?;
    let b_tabs = web
        .cdp_targets(port, "root-b")
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(a_tabs.len(), 2, "root-a 应有 2 个标签: {a_tabs:?}");
    assert!(a_tabs.iter().any(|t| t.title == "AgentPageA"));
    assert_eq!(
        b_tabs.len(),
        1,
        "root-b 应不受影响保持 1 个标签: {b_tabs:?}"
    );

    let _ = pw.kill().await;
    proxy.shutdown_handle().notify_waiters();
    web.shutdown_all().await;
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}

async fn send_json<S>(sink: &mut S, val: Value) -> Result<(), String>
where
    S: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    sink.send(Message::Text(val.to_string().into()))
        .await
        .map_err(|e| e.to_string())
}

async fn recv_json<S>(stream: &mut S) -> Result<Value, String>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    while let Some(Ok(msg)) = stream.next().await {
        if let Message::Text(text) = msg {
            return serde_json::from_str(&text).map_err(|e| e.to_string());
        }
    }
    Err("WebSocket 提前关闭".into())
}

#[tokio::test]
async fn proxy_blocks_unowned_or_foreign_pages_and_verifies_opener_and_create_result()
-> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let tmp = std::env::temp_dir().join(format!("mesh-proxy-iso-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&tmp).map_err(|e| e.to_string())?;
        let (tx, _) = broadcast::channel(32);
        let web = WebPreviewManager::new(tmp.clone(), tx);
        web.proxy_register_target("t-a", "root-a").await;
        web.proxy_register_target("t-b", "root-b").await;

        let c_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
        let c_port = c_listener.local_addr().map_err(|e| e.to_string())?.port();
        let u_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
        let u_port = u_listener.local_addr().map_err(|e| e.to_string())?.port();

        let web_relay = web.clone();
        let relay = tokio::spawn(async move {
            let Ok((c_sock, _)) = c_listener.accept().await else { return };
            let Ok(c_ws) = tokio_tungstenite::accept_async(super::PrefixedStream::new(Vec::new(), c_sock)).await else { return };
            let Ok((u_ws, _)) =
                tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{u_port}/devtools/browser/fake")).await
            else {
                return;
            };
            super::run_filtered_relay(web_relay, "root-a".into(), c_ws, u_ws).await;
        });

        let client_fut = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{c_port}/ws"));
        let up_fut = async {
            let (u_sock, _) = u_listener.accept().await.map_err(|e| e.to_string())?;
            tokio_tungstenite::accept_async(u_sock).await.map_err(|e| e.to_string())
        };
        let (client_res, up_res) = tokio::join!(client_fut, up_fut);
        let (mut client, _) = client_res.map_err(|e| e.to_string())?;
        let mut upstream = up_res?;

        // 1. 禁止 attach / activate / close / getTargetInfo 访问无主页面或其他会话页面，禁止伪造 sessionId。
        for (id, msg) in [
            (1, json!({"id": 1, "method": "Target.attachToTarget", "params": {"targetId": "t-unowned"}})),
            (2, json!({"id": 2, "method": "Target.attachToTarget", "params": {"targetId": "t-b"}})),
            (3, json!({"id": 3, "method": "Target.activateTarget", "params": {"targetId": "t-unowned"}})),
            (4, json!({"id": 4, "method": "Target.activateTarget", "params": {"targetId": "t-b"}})),
            (5, json!({"id": 5, "method": "Target.closeTarget", "params": {"targetId": "t-unowned"}})),
            (6, json!({"id": 6, "method": "Target.getTargetInfo", "params": {"targetId": "t-unowned"}})),
            (7, json!({"id": 7, "sessionId": "S-FOREIGN", "method": "Runtime.evaluate", "params": {"expression": "1"}})),
        ] {
            send_json(&mut client, msg).await?;
            let resp = recv_json(&mut client).await?;
            assert_eq!(resp["id"], id);
            assert!(resp.get("error").is_some(), "请求 #{id} 必须被拒绝: {resp}");
        }

        // 2. 合法本会话 attach 与 getTargets 过滤无主/他会话页面。
        send_json(&mut client, json!({"id": 8, "method": "Target.attachToTarget", "params": {"targetId": "t-a", "flatten": true}})).await?;
        assert_eq!(recv_json(&mut upstream).await?["id"], 8);
        send_json(&mut upstream, json!({"id": 8, "result": {"sessionId": "S-A"}})).await?;
        assert_eq!(recv_json(&mut client).await?["result"]["sessionId"], "S-A");
        send_json(&mut client, json!({"id": 9, "method": "Target.getTargets"})).await?;
        assert_eq!(recv_json(&mut upstream).await?["id"], 9);
        send_json(&mut upstream, json!({"id": 9, "result": {"targetInfos": [
            {"targetId": "t-a", "type": "page", "url": "https://a.test"},
            {"targetId": "t-b", "type": "page", "url": "https://b.test"},
            {"targetId": "t-unowned", "type": "page", "url": "https://ext.test"},
            {"targetId": "t-gt-frame", "type": "page", "openerFrameId": "t-a", "url": "https://a.test/f"}
        ]}})).await?;
        let gt = recv_json(&mut client).await?;
        let arr = gt["result"]["targetInfos"].as_array().ok_or("targetInfos 缺失")?;
        let ids: Vec<&str> = arr.iter().filter_map(|v| v["targetId"].as_str()).collect();
        assert_eq!(ids, vec!["t-a", "t-gt-frame"]);

        // 3. Target.createTarget 进行中，绝不凭 creating 抢占并发无主页面；只认 createTarget 响应中的 targetId。
        send_json(&mut client, json!({"id": 10, "method": "Target.createTarget", "params": {"url": "about:blank"}})).await?;
        assert_eq!(recv_json(&mut upstream).await?["id"], 10);
        for ev in [
            json!({"method": "Target.attachedToTarget", "params": {"sessionId": "S-RACE", "waitingForDebugger": true, "targetInfo": {"targetId": "t-unowned-race", "type": "page", "url": "about:blank"}}}),
            json!({"method": "Target.attachedToTarget", "params": {"sessionId": "S-NEW-A", "waitingForDebugger": true, "targetInfo": {"targetId": "t-new-a", "type": "page", "url": "about:blank"}}}),
            json!({"id": 10, "result": {"targetId": "t-new-a"}}),
        ] {
            send_json(&mut upstream, ev).await?;
        }
        assert_eq!(recv_json(&mut client).await?["params"]["targetInfo"]["targetId"], "t-new-a");
        assert_eq!(recv_json(&mut client).await?["result"]["targetId"], "t-new-a");
        assert_eq!(recv_json(&mut upstream).await?["sessionId"], "S-RACE");
        assert_eq!(recv_json(&mut upstream).await?["params"]["sessionId"], "S-RACE");
        assert_eq!(web.proxy_owner_of("t-new-a").await.as_deref(), Some("root-a"));
        assert_eq!(web.proxy_owner_of("t-unowned-race").await, None);

        // 4. 合法 openerFrameId 可核实匹配本会话，他会话或未知 openerFrameId 必须拒绝并 detach。
        for ev in [
            json!({"method": "Target.attachedToTarget", "params": {"sessionId": "S-POP-A", "targetInfo": {"targetId": "t-pop-a", "type": "page", "url": "https://a.test/pop", "openerFrameId": "t-a"}}}),
            json!({"method": "Target.attachedToTarget", "params": {"sessionId": "S-POP-B", "waitingForDebugger": true, "targetInfo": {"targetId": "t-pop-b", "type": "page", "url": "https://b.test/pop", "openerFrameId": "t-b"}}}),
            json!({"method": "Target.attachedToTarget", "params": {"sessionId": "S-POP-UNK", "waitingForDebugger": true, "targetInfo": {"targetId": "t-pop-unk", "type": "page", "url": "https://ext.test/pop", "openerFrameId": "subframe-unknown"}}}),
            json!({"method": "Target.targetDestroyed", "params": {"targetId": "t-unowned"}}),
            json!({"method": "Target.targetDestroyed", "params": {"targetId": "t-a"}}),
        ] {
            send_json(&mut upstream, ev).await?;
        }
        assert_eq!(recv_json(&mut client).await?["params"]["targetInfo"]["targetId"], "t-pop-a");
        assert_eq!(recv_json(&mut client).await?["params"]["targetId"], "t-a");
        for sid in ["S-POP-B", "S-POP-UNK"] {
            assert_eq!(recv_json(&mut upstream).await?["sessionId"], sid);
            assert_eq!(recv_json(&mut upstream).await?["params"]["sessionId"], sid);
        }
        assert_eq!(web.proxy_owner_of("t-pop-a").await.as_deref(), Some("root-a"));
        assert_eq!(web.proxy_owner_of("t-pop-b").await, None);
        assert_eq!(web.proxy_owner_of("t-pop-unk").await, None);

        assert_eq!(web.proxy_owner_of("t-a").await, None);
        // 关闭请求本身不能删除归属；错误回执、显式失败都允许同一标签重试。
        for (id, reply) in [
            (20, json!({"id":20,"error":{"code":-1}})),
            (21, json!({"id":21,"result":{"success":false}})),
            (22, json!({"id":22,"result":{"success":true}})),
        ] {
            send_json(&mut client, json!({"id":id,"method":"Target.closeTarget","params":{"targetId":"t-new-a"}})).await?;
            assert_eq!(recv_json(&mut upstream).await?["id"], id);
            assert_eq!(web.proxy_owner_of("t-new-a").await.as_deref(), Some("root-a"));
            send_json(&mut upstream, reply).await?;
            assert_eq!(recv_json(&mut client).await?["id"], id);
            assert_eq!(web.proxy_owner_of("t-new-a").await.as_deref(), (id != 22).then_some("root-a"));
        }
        drop(client);
        drop(upstream);
        relay.await.map_err(|e| e.to_string())?;
        let _ = std::fs::remove_dir_all(&tmp);
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[test]
fn parses_proxy_token_and_browser_ws_path() {
    assert_eq!(
        super::split_token_path("/abc123/json/version/"),
        Some(("abc123", "json/version/"))
    );
    assert_eq!(
        super::split_token_path("/abc123/devtools/browser/uuid-1?foo=1"),
        Some(("abc123", "devtools/browser/uuid-1"))
    );
    assert_eq!(
        super::extract_ws_path("ws://127.0.0.1:9222/devtools/browser/uuid-1"),
        Some("/devtools/browser/uuid-1")
    );
}

#[tokio::test(start_paused = true)]
async fn stalled_relay_write_exits_at_the_deadline() {
    let (io, _blocked_reader) = tokio::io::duplex(1);
    let mut socket = tokio_tungstenite::WebSocketStream::from_raw_socket(
        io,
        tokio_tungstenite::tungstenite::protocol::Role::Server,
        None,
    )
    .await;
    let before = tokio::time::Instant::now();
    let result = tokio::time::timeout(
        super::WRITE_TIMEOUT * 2,
        super::write(&mut socket, Message::Text("blocked".into())),
    )
    .await;
    assert!(matches!(result, Ok(false)));
    assert_eq!(before.elapsed(), super::WRITE_TIMEOUT);
}

#[test]
fn webp_header_yields_physical_dimensions() {
    let header = b"RIFF\x16\0\0\0WEBPVP8 \x0a\0\0\0\0\0\0\x9d\x01\x2a\x48\x03\xf0\x05";
    assert_eq!(webp_size(header), Some((840, 1520)));
    assert_eq!(webp_size(&header[..28]), None);
    assert_eq!(webp_size(b"RIFF....NOTP"), None);
}
