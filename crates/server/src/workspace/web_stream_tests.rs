use super::*;
use tokio::io::{DuplexStream, duplex};
use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

async fn next_command(ws: &mut WebSocketStream<DuplexStream>, method: &str) -> Value {
    loop {
        let msg = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let value: Value = serde_json::from_str(&msg).unwrap();
        if value["method"] == method {
            return value;
        }
    }
}

async fn send_json(ws: &mut WebSocketStream<DuplexStream>, value: Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

fn mailbox() -> Arc<WebFrames> {
    let frames = Arc::new(WebFrames::default());
    frames.attach(1, "tab");
    frames
}

async fn next_image(rx: &WebFrames) -> String {
    match rx.recv().await.event {
        Event::WebScreencastFrame { image_base64, .. } => image_base64,
        _ => panic!("预期收到网页画面帧"),
    }
}

async fn move_pointer(
    ctrl: &mpsc::Sender<CdpControl>,
    ws: &mut WebSocketStream<DuplexStream>,
    x: i32,
    buttons: u8,
) {
    ctrl.send(CdpControl::Input(WebCdpInputEvent::MouseMove {
        x,
        y: 20,
        buttons,
    }))
    .await
    .unwrap();
    next_command(ws, "Input.dispatchMouseEvent").await;
}

async fn screencast(ws: &mut WebSocketStream<DuplexStream>, session: i32, data: &str) {
    send_json(
        ws,
        json!({
            "method": "Page.screencastFrame",
            "params": {"sessionId": session, "data": data}
        }),
    )
    .await;
    next_command(ws, "Page.screencastFrameAck").await;
}

#[tokio::test(start_paused = true)]
async fn hover_preserves_high_resolution_and_drag_keeps_live_stream() {
    tokio::time::timeout(Duration::from_secs(4), async {
        let (hub, browser) = duplex(16 * 1024);
        let ws = WebSocketStream::from_raw_socket(hub, Role::Client, None).await;
        let mut browser = WebSocketStream::from_raw_socket(browser, Role::Server, None).await;
        let (ctrl, ctrl_rx) = mpsc::channel(8);
        let rx = mailbox();
        let task = tokio::spawn(run_cdp_loop(
            ws,
            ctrl_rx,
            rx.clone(),
            1,
            "session".into(),
            "tab".into(),
            CdpViewport::from_request(800, 600, Some(2), Some(false)),
        ));
        let shot = next_command(&mut browser, "Page.captureScreenshot").await;
        // 首帧高清截图仍在等待时，真实悬停变化也必须安排补拍。
        move_pointer(&ctrl, &mut browser, 10, 0).await;
        screencast(&mut browser, 10, "first-hover-jpeg").await;
        assert_eq!(next_image(&rx).await, "first-hover-jpeg");
        send_json(
            &mut browser,
            json!({"id": shot["id"], "result": {"data": "initial-webp"}}),
        )
        .await;
        assert_eq!(next_image(&rx).await, "initial-webp");
        let refined = next_command(&mut browser, "Page.captureScreenshot").await;
        send_json(
            &mut browser,
            json!({"id": refined["id"], "result": {"data": "first-hover-webp"}}),
        )
        .await;
        assert_eq!(next_image(&rx).await, "first-hover-webp");

        move_pointer(&ctrl, &mut browser, 20, 0).await;
        screencast(&mut browser, 20, "hover-jpeg").await;
        move_pointer(&ctrl, &mut browser, 21, 0).await;
        assert!(rx.take().is_none());
        let shot = next_command(&mut browser, "Page.captureScreenshot").await;
        assert_eq!(shot["params"]["format"], "webp");

        // 截图尚未返回时鼠标已移动到另一处，必须保留补拍机会。
        move_pointer(&ctrl, &mut browser, 40, 0).await;
        screencast(&mut browser, 40, "new-hover-jpeg").await;
        send_json(
            &mut browser,
            json!({"id": shot["id"], "result": {"data": "hover-webp"}}),
        )
        .await;
        assert_eq!(next_image(&rx).await, "hover-webp");
        let latest = next_command(&mut browser, "Page.captureScreenshot").await;
        send_json(
            &mut browser,
            json!({"id": latest["id"], "result": {"data": "new-hover-webp"}}),
        )
        .await;
        assert_eq!(next_image(&rx).await, "new-hover-webp");

        move_pointer(&ctrl, &mut browser, 60, 1).await;
        screencast(&mut browser, 60, "drag-jpeg").await;
        assert_eq!(next_image(&rx).await, "drag-jpeg");

        drop(ctrl);
        assert!(matches!(task.await.unwrap(), CdpLoopExit::Normal));
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn first_frame_stall_is_detected_during_input() {
    tokio::time::timeout(FIRST_FRAME_STALL_TIMEOUT + Duration::from_secs(2), async {
        let (hub, browser) = duplex(16 * 1024);
        let ws = WebSocketStream::from_raw_socket(hub, Role::Client, None).await;
        let mut browser = WebSocketStream::from_raw_socket(browser, Role::Server, None).await;
        let (ctrl, ctrl_rx) = mpsc::channel(8);
        let rx = mailbox();
        let task = tokio::spawn(run_cdp_loop(
            ws,
            ctrl_rx,
            rx.clone(),
            1,
            "session".into(),
            "tab".into(),
            CdpViewport::from_request(800, 600, Some(2), Some(false)),
        ));
        next_command(&mut browser, "Page.captureScreenshot").await;
        // 先在截止前确认拖动仍被处理；拖动触发的补帧不能重置首帧超时。
        let started = tokio::time::Instant::now();
        tokio::time::advance(FIRST_FRAME_STALL_TIMEOUT - Duration::from_millis(1)).await;
        move_pointer(&ctrl, &mut browser, 20, 1).await;
        assert!(!task.is_finished());
        assert!(matches!(task.await.unwrap(), CdpLoopExit::FrameUnavailable));
        assert_eq!(started.elapsed(), FIRST_FRAME_STALL_TIMEOUT);
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn transient_first_screenshot_failure_recovers_without_closing_stream() {
    tokio::time::timeout(Duration::from_secs(3), async {
        let (hub, browser) = duplex(16 * 1024);
        let ws = WebSocketStream::from_raw_socket(hub, Role::Client, None).await;
        let mut browser = WebSocketStream::from_raw_socket(browser, Role::Server, None).await;
        let (ctrl, ctrl_rx) = mpsc::channel(8);
        let rx = mailbox();
        let task = tokio::spawn(run_cdp_loop(
            ws,
            ctrl_rx,
            rx.clone(),
            1,
            "session".into(),
            "tab".into(),
            CdpViewport::from_request(800, 600, Some(2), Some(false)),
        ));
        let shot = next_command(&mut browser, "Page.captureScreenshot").await;
        send_json(&mut browser, json!({"id":shot["id"],"error":{"code":-32000,"message":"Unable to capture screenshot"}})).await;
        let retry = next_command(&mut browser, "Page.captureScreenshot").await;
        send_json(&mut browser, json!({"id":retry["id"],"result":{"data":"recovered-webp"}})).await;
        assert_eq!(next_image(&rx).await, "recovered-webp");
        drop(ctrl);
        assert!(matches!(task.await.unwrap(), CdpLoopExit::Normal));
    }).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn trailing_screencast_never_overwrites_hi_res_webp_after_scroll_settles() {
    tokio::time::timeout(Duration::from_secs(4), async {
        let (hub, browser) = duplex(16 * 1024);
        let ws = WebSocketStream::from_raw_socket(hub, Role::Client, None).await;
        let mut browser = WebSocketStream::from_raw_socket(browser, Role::Server, None).await;
        let (ctrl, ctrl_rx) = mpsc::channel(8);
        let rx = mailbox();
        let task = tokio::spawn(run_cdp_loop(
            ws,
            ctrl_rx,
            rx.clone(),
            1,
            "session".into(),
            "tab".into(),
            CdpViewport::from_request(1280, 800, Some(2), Some(false)),
        ));
        let init_shot = next_command(&mut browser, "Page.captureScreenshot").await;
        send_json(
            &mut browser,
            json!({"id": init_shot["id"], "result": {"data": "init-webp"}}),
        )
        .await;
        assert_eq!(next_image(&rx).await, "init-webp");

        // 触发滚轮滑动：运动中放行高分 screencast，静止 220ms 后补发高清 WebP。
        ctrl.send(CdpControl::Input(WebCdpInputEvent::Wheel {
            x: 200,
            y: 200,
            delta_x: 0,
            delta_y: 120,
        }))
        .await
        .unwrap();
        next_command(&mut browser, "Input.dispatchMouseEvent").await;
        screencast(&mut browser, 1, "scroll-live-jpeg").await;
        assert_eq!(next_image(&rx).await, "scroll-live-jpeg");

        let refine_shot = next_command(&mut browser, "Page.captureScreenshot").await;
        send_json(
            &mut browser,
            json!({"id": refine_shot["id"], "result": {"data": "scroll-settled-webp"}}),
        )
        .await;
        assert_eq!(next_image(&rx).await, "scroll-settled-webp");

        // 仍在运动窗口内但无新滚轮输入时，迟到的 screencast 帧不得覆盖已落地的高清 WebP。
        screencast(&mut browser, 2, "stale-trailing-jpeg").await;
        assert!(rx.take().is_none());

        drop(ctrl);
        assert!(matches!(task.await.unwrap(), CdpLoopExit::Normal));
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn late_shots_after_drag_and_main_navigation_are_discarded() {
    tokio::time::timeout(Duration::from_secs(4), async {
        let (hub, browser) = duplex(16 * 1024);
        let ws = WebSocketStream::from_raw_socket(hub, Role::Client, None).await;
        let mut browser = WebSocketStream::from_raw_socket(browser, Role::Server, None).await;
        let (ctrl, ctrl_rx) = mpsc::channel(8);
        let rx = mailbox();
        let task = tokio::spawn(run_cdp_loop(
            ws,
            ctrl_rx,
            rx.clone(),
            1,
            "session".into(),
            "tab".into(),
            CdpViewport::from_request(800, 600, Some(2), Some(false)),
        ));
        let init = next_command(&mut browser, "Page.captureScreenshot").await;
        move_pointer(&ctrl, &mut browser, 30, 1).await;
        screencast(&mut browser, 1, "live").await;
        assert_eq!(next_image(&rx).await, "live");
        send_json(
            &mut browser,
            json!({"id":init["id"],"result":{"data":"old"}}),
        )
        .await;
        let refine = next_command(&mut browser, "Page.captureScreenshot").await;
        assert!(rx.take().is_none());
        send_json(
            &mut browser,
            json!({"method":"Page.frameNavigated","params":{"frame":{"url":"https://new.test/"}}}),
        )
        .await;
        send_json(
            &mut browser,
            json!({"id":refine["id"],"result":{"data":"old-page"}}),
        )
        .await;
        let fresh = next_command(&mut browser, "Page.captureScreenshot").await;
        assert!(rx.take().is_none());
        send_json(
            &mut browser,
            json!({"id":fresh["id"],"result":{"data":"new-page"}}),
        )
        .await;
        assert_eq!(next_image(&rx).await, "new-page");
        drop(ctrl);
        assert!(matches!(task.await.unwrap(), CdpLoopExit::Normal));
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn main_navigation_discards_queued_frame_and_resets_stream_cooldown() {
    tokio::time::timeout(Duration::from_secs(2), async {
        let (hub, browser) = duplex(16 * 1024);
        let ws = WebSocketStream::from_raw_socket(hub, Role::Client, None).await;
        let mut browser = WebSocketStream::from_raw_socket(browser, Role::Server, None).await;
        let (ctrl, ctrl_rx) = mpsc::channel(8);
        let rx = mailbox();
        let task = tokio::spawn(run_cdp_loop(
            ws,
            ctrl_rx,
            rx.clone(),
            1,
            "session".into(),
            "tab".into(),
            CdpViewport::from_request(800, 600, Some(2), None),
        ));
        next_command(&mut browser, "Page.captureScreenshot").await;
        screencast(&mut browser, 1, "old").await;
        let at = Instant::now();
        send_json(
            &mut browser,
            json!({"method":"Page.frameNavigated","params":{"frame":{"url":"https://new.test/"}}}),
        )
        .await;
        // CDP 帧和控制消息是独立输入，使用同一读流内的空帧 ACK 作为导航屏障。
        send_json(
            &mut browser,
            json!({"method":"Page.screencastFrame","params":{"sessionId":2}}),
        )
        .await;
        next_command(&mut browser, "Page.screencastFrameAck").await;
        assert!(rx.take().is_none());
        screencast(&mut browser, 3, "new").await;
        assert!(at.elapsed() < MIN_STREAM_FRAME_INTERVAL);
        assert_eq!(next_image(&rx).await, "new");
        drop(ctrl);
        assert!(matches!(task.await.unwrap(), CdpLoopExit::Normal));
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn closing_a_full_control_channel_discards_buffered_input_and_navigation() {
    tokio::time::timeout(Duration::from_secs(1), async {
        let (hub, browser) = duplex(16 * 1024);
        let ws = WebSocketStream::from_raw_socket(hub, Role::Client, None).await;
        let mut browser = WebSocketStream::from_raw_socket(browser, Role::Server, None).await;
        let (ctrl, ctrl_rx) = mpsc::channel(2);
        let task = tokio::spawn(run_cdp_loop(
            ws,
            ctrl_rx,
            mailbox(),
            1,
            "session".into(),
            "tab".into(),
            CdpViewport::from_request(800, 600, Some(2), Some(false)),
        ));
        next_command(&mut browser, "Page.captureScreenshot").await;
        ctrl.try_send(CdpControl::Input(WebCdpInputEvent::MouseMove {
            x: 11,
            y: 12,
            buttons: 1,
        }))
        .unwrap();
        ctrl.try_send(CdpControl::Navigate(CdpNav::Reload)).unwrap();
        drop(ctrl);
        assert!(matches!(task.await.unwrap(), CdpLoopExit::Normal));
        let first = browser.next().await.unwrap().unwrap().into_text().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&first).unwrap()["method"],
            "Page.stopScreencast"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn frame_slots_overwrite_per_tab_and_drop_detached_generations() {
    let frames = mailbox();
    let other = mailbox();
    frames.attach(2, "second");
    let publish = |generation, data: &str| {
        frames.publish(
            generation,
            EventEnvelope {
                seq: 0,
                ts: 1,
                session_id: None,
                event: Event::WebScreencastFrame {
                    tab_id: generation.to_string(),
                    target_url: String::new(),
                    title: String::new(),
                    image_base64: data.into(),
                    width: 800,
                    height: 600,
                },
            },
        )
    };
    publish(1, "old");
    publish(2, "second");
    publish(1, "latest");
    assert!(other.take().is_none());
    tokio::time::timeout(Duration::from_secs(1), async {
        assert_eq!(next_image(&frames).await, "latest");
        publish(1, "next");
        assert_eq!(next_image(&frames).await, "second");
    })
    .await
    .unwrap();
    frames.detach(1);
    publish(1, "stale");
    assert!(frames.take().is_none());
}

#[tokio::test]
async fn abandoned_eval_releases_its_slot_before_next_request() {
    use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
    tokio::time::timeout(Duration::from_secs(3), async {
        let (a, b) = tokio::io::duplex(65536);
        let client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let mut browser = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        let (tx, rx) = mpsc::channel(64);
        let worker = tokio::spawn(run_cdp_loop(
            client,
            rx,
            Arc::default(),
            1,
            "s".into(),
            "tab".into(),
            CdpViewport::from_request(800, 600, None, None),
        ));
        let request = || {
            let (reply, recv) = oneshot::channel();
            tx.try_send(CdpControl::ExtractSelection { reply }).unwrap();
            recv
        };
        let mut held = Vec::new();
        for _ in 0..MAX_PENDING_EVALS {
            held.push(request());
        }
        assert!(request().await.unwrap().is_err());
        held.pop();
        let accepted = request();
        let mut evals = 0;
        while let Some(Ok(Message::Text(text))) = browser.next().await {
            let msg: Value = serde_json::from_str(&text).unwrap();
            if msg["method"] != "Runtime.evaluate" {
                continue;
            }
            evals += 1;
            if evals > MAX_PENDING_EVALS {
                let response = json!({"id": msg["id"], "result":{"result":{"value":"ok"}}});
                browser
                    .send(Message::Text(response.to_string().into()))
                    .await
                    .unwrap();
                break;
            }
        }
        assert_eq!(accepted.await.unwrap().unwrap(), "ok");
        drop(tx);
        worker.await.unwrap();
    })
    .await
    .unwrap();
}
