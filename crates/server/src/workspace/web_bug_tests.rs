//! Web 引擎回归测试：覆盖 Screencast 尺寸溢出、视口夹紧、弹窗状态机与租约清理顺序。

use super::*;
use tokio::io::{DuplexStream, duplex};
use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

async fn next_method(ws: &mut WebSocketStream<DuplexStream>, method: &str) -> Value {
    loop {
        let msg = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let val: Value = serde_json::from_str(&msg).unwrap();
        if val["method"] == method {
            return val;
        }
    }
}

#[test]
fn parse_screencast_dims_rejects_zero_and_u32_overflow() {
    let wrap = json!({"metadata": {"deviceWidth": 4294967296u64, "deviceHeight": 0}});
    assert_eq!(ext::parse_screencast_dims(&wrap, 800, 600), (800, 600));
    assert_eq!(ext::parse_screencast_dims(&wrap, 0, 0), (1, 1));
    let huge_f = json!({"metadata": {"deviceWidth": 1e30, "deviceHeight": 640.0}});
    assert_eq!(ext::parse_screencast_dims(&huge_f, 800, 600), (800, 640));
    let ok = json!({"metadata": {"deviceWidth": 1280, "deviceHeight": 720}});
    assert_eq!(ext::parse_screencast_dims(&ok, 800, 600), (1280, 720));
}

#[tokio::test]
async fn malformed_dialog_opening_ignored_and_stale_handle_dropped() {
    let (hub, browser) = duplex(16 * 1024);
    let ws = WebSocketStream::from_raw_socket(hub, Role::Client, None).await;
    let mut browser = WebSocketStream::from_raw_socket(browser, Role::Server, None).await;
    let (ctrl, ctrl_rx) = mpsc::channel(8);
    let task = tokio::spawn(run_cdp_loop_with_ctx(
        ws,
        ctrl_rx,
        Arc::default(),
        CdpLoopCtx {
            generation: 1,
            session_id: "s1".into(),
            tab_id: "t1".into(),
            viewport: CdpViewport {
                width: 100_000,
                height: 100_000,
                dpr: 255,
                mobile: false,
            },
            interactive: true,
            target_stream_lease: None,
        },
    ));
    let metrics = next_method(&mut browser, "Emulation.setDeviceMetricsOverride").await;
    assert_eq!(metrics["params"]["width"], 1920);
    assert_eq!(metrics["params"]["height"], 1600);
    assert_eq!(metrics["params"]["deviceScaleFactor"], 2);
    next_method(&mut browser, "Page.captureScreenshot").await;

    browser
        .send(Message::Text(
            json!({"method": "Page.javascriptDialogOpening", "params": {"type": "bogus"}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    // 使用无害的 Wheel 作为同步屏障，确保畸形弹窗事件已先被处理且未置位 dialog_open。
    ctrl.send(CdpControl::HandleDialog {
        accept: true,
        prompt_text: None,
    })
    .await
    .unwrap();
    ctrl.send(CdpControl::Input(WebCdpInputEvent::Wheel {
        x: 1,
        y: 1,
        delta_x: 0,
        delta_y: 1,
    }))
    .await
    .unwrap();
    let mut seen_handle = 0u32;
    loop {
        let msg = browser.next().await.unwrap().unwrap().into_text().unwrap();
        let val: Value = serde_json::from_str(&msg).unwrap();
        if val["method"] == "Page.handleJavaScriptDialog" {
            seen_handle += 1;
        }
        if val["method"] == "Input.dispatchMouseEvent" {
            break;
        }
    }
    assert_eq!(seen_handle, 0);
    drop(ctrl);
    assert!(matches!(task.await.unwrap(), CdpLoopExit::Normal));
}

#[tokio::test]
async fn shutdown_keeps_lease_until_clear_and_validates_single_dialog_reply() {
    let counts = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let lease = TargetStreamLease::acquire(&counts, "t-shut");
    let (hub, browser) = duplex(16 * 1024);
    let ws = WebSocketStream::from_raw_socket(hub, Role::Client, None).await;
    let mut browser = WebSocketStream::from_raw_socket(browser, Role::Server, None).await;
    let (ctrl, ctrl_rx) = mpsc::channel(8);
    let frames = Arc::new(WebFrames::default());
    frames.attach(1, "t1");
    let task = tokio::spawn(run_cdp_loop_with_ctx(
        ws,
        ctrl_rx,
        frames.clone(),
        CdpLoopCtx {
            generation: 1,
            session_id: "s1".into(),
            tab_id: "t1".into(),
            viewport: CdpViewport::from_request(800, 600, Some(2), Some(false)),
            interactive: true,
            target_stream_lease: Some(lease),
        },
    ));
    next_method(&mut browser, "Page.captureScreenshot").await;
    // 打开合法弹窗后等待事件入队，确保 dialog_open 已置位后再发两次 HandleDialog。
    browser
        .send(Message::Text(
            json!({"method": "Page.javascriptDialogOpening", "params": {"type": "alert", "message": "hi"}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let ev = tokio::time::timeout(Duration::from_secs(2), frames.recv())
        .await
        .unwrap();
    assert!(matches!(ev.event, Event::WebDialogOpening { .. }));

    ctrl.send(CdpControl::HandleDialog {
        accept: true,
        prompt_text: None,
    })
    .await
    .unwrap();
    ctrl.send(CdpControl::HandleDialog {
        accept: false,
        prompt_text: None,
    })
    .await
    .unwrap();
    let handle_cmd = next_method(&mut browser, "Page.handleJavaScriptDialog").await;
    assert_eq!(handle_cmd["params"]["accept"], true);

    browser
        .send(Message::Text(
            json!({"method": "Page.javascriptDialogClosed", "params": {"result": true}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    // 收到关弹窗后触发的补帧截图作为屏障，确保闭环清理完毕再 drop(ctrl)。
    next_method(&mut browser, "Page.captureScreenshot").await;
    drop(ctrl);

    let mut extra_handles = 0usize;
    let mut saw_clear = false;
    while let Some(Ok(Message::Text(text))) = browser.next().await {
        let val: Value = serde_json::from_str(&text).unwrap();
        if val["method"] == "Page.handleJavaScriptDialog" {
            extra_handles += 1;
        }
        if val["method"] == "Emulation.clearDeviceMetricsOverride" {
            saw_clear = true;
        }
    }
    assert_eq!(extra_handles, 0, "过时二次弹窗应答必须被丢弃");
    assert!(saw_clear, "唯一持有者退出时必须清理视口");
    assert!(matches!(task.await.unwrap(), CdpLoopExit::Normal));
    assert!(counts.lock().unwrap().is_empty(), "退出后租约必须释放");
    assert!(frames.take().is_none());
}

#[test]
fn cdp_input_clamps_extremes_masks_bits_handles_zwj_and_strips_nul_text() {
    use crate::workspace::web_cdp::cdp_input_messages;
    use mesh_protocol::WebCdpInputEvent;

    let wheel = cdp_input_messages(WebCdpInputEvent::Wheel {
        x: i32::MAX,
        y: i32::MIN,
        delta_x: 999_999,
        delta_y: -999_999,
    });
    assert_eq!(wheel[0].1["x"], 16_384);
    assert_eq!(wheel[0].1["y"], -16_384);
    assert_eq!(wheel[0].1["deltaX"], 10_000);
    assert_eq!(wheel[0].1["deltaY"], -10_000);

    let mv = cdp_input_messages(WebCdpInputEvent::MouseMove {
        x: 10,
        y: 20,
        buttons: 0xff,
    });
    assert_eq!(mv[0].1["buttons"], 0x1f);

    let sc = cdp_input_messages(WebCdpInputEvent::Shortcut {
        key: "c".into(),
        modifiers: 0xff,
    });
    assert_eq!(sc[0].1["modifiers"], 0x0f);

    let emoji = cdp_input_messages(WebCdpInputEvent::Key {
        key: "👨‍👩‍👧‍👦".into()
    });
    assert_eq!(emoji[0].1["code"], "");
    assert_eq!(emoji[0].1["text"], "👨‍👩‍👧‍👦");

    assert!(
        cdp_input_messages(WebCdpInputEvent::Text {
            text: "\0\0".into()
        })
        .is_empty()
    );
    let cleaned = cdp_input_messages(WebCdpInputEvent::Text {
        text: "a\0b".into(),
    });
    assert_eq!(cleaned[0].1["text"], "ab");
}
