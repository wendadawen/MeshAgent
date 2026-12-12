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

async fn next_image(rx: &mut broadcast::Receiver<EventEnvelope>) -> String {
    match rx.recv().await.unwrap().event {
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
        let (tx, mut rx) = broadcast::channel(16);
        let task = tokio::spawn(run_cdp_loop(
            ws,
            ctrl_rx,
            tx,
            "session".into(),
            "tab".into(),
            CdpViewport::from_request(800, 600, Some(2), Some(false)),
            None,
        ));
        let shot = next_command(&mut browser, "Page.captureScreenshot").await;
        // 首帧高清截图仍在等待时，真实悬停变化也必须安排补拍。
        move_pointer(&ctrl, &mut browser, 10, 0).await;
        screencast(&mut browser, 10, "first-hover-jpeg").await;
        assert_eq!(next_image(&mut rx).await, "first-hover-jpeg");
        send_json(
            &mut browser,
            json!({"id": shot["id"], "result": {"data": "initial-png"}}),
        )
        .await;
        assert_eq!(next_image(&mut rx).await, "initial-png");
        let refined = next_command(&mut browser, "Page.captureScreenshot").await;
        send_json(
            &mut browser,
            json!({"id": refined["id"], "result": {"data": "first-hover-png"}}),
        )
        .await;
        assert_eq!(next_image(&mut rx).await, "first-hover-png");

        move_pointer(&ctrl, &mut browser, 20, 0).await;
        screencast(&mut browser, 20, "hover-jpeg").await;
        move_pointer(&ctrl, &mut browser, 21, 0).await;
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        let shot = next_command(&mut browser, "Page.captureScreenshot").await;
        assert_eq!(shot["params"]["format"], "png");

        // 截图尚未返回时鼠标已移动到另一处，必须保留补拍机会。
        move_pointer(&ctrl, &mut browser, 40, 0).await;
        screencast(&mut browser, 40, "new-hover-jpeg").await;
        send_json(
            &mut browser,
            json!({"id": shot["id"], "result": {"data": "hover-png"}}),
        )
        .await;
        assert_eq!(next_image(&mut rx).await, "hover-png");
        let latest = next_command(&mut browser, "Page.captureScreenshot").await;
        send_json(
            &mut browser,
            json!({"id": latest["id"], "result": {"data": "new-hover-png"}}),
        )
        .await;
        assert_eq!(next_image(&mut rx).await, "new-hover-png");

        move_pointer(&ctrl, &mut browser, 60, 1).await;
        screencast(&mut browser, 60, "drag-jpeg").await;
        assert_eq!(next_image(&mut rx).await, "drag-jpeg");

        ctrl.send(CdpControl::Detach).await.unwrap();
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
        let (tx, _rx) = broadcast::channel(16);
        let task = tokio::spawn(run_cdp_loop(
            ws,
            ctrl_rx,
            tx,
            "session".into(),
            "tab".into(),
            CdpViewport::from_request(800, 600, Some(2), Some(false)),
            None,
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
        let (tx, mut rx) = broadcast::channel(16);
        let task = tokio::spawn(run_cdp_loop(ws, ctrl_rx, tx, "session".into(), "tab".into(),
            CdpViewport::from_request(800,600,Some(2),Some(false)), None));
        let shot = next_command(&mut browser, "Page.captureScreenshot").await;
        send_json(&mut browser, json!({"id":shot["id"],"error":{"code":-32000,"message":"Unable to capture screenshot"}})).await;
        let retry = next_command(&mut browser, "Page.captureScreenshot").await;
        send_json(&mut browser, json!({"id":retry["id"],"result":{"data":"recovered-png"}})).await;
        assert_eq!(next_image(&mut rx).await, "recovered-png");
        ctrl.send(CdpControl::Detach).await.unwrap();
        assert!(matches!(task.await.unwrap(), CdpLoopExit::Normal));
    }).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn attachment_navigation_reports_download_and_can_navigate_again() {
    tokio::time::timeout(Duration::from_secs(3), async {
        let (hub, browser) = duplex(16 * 1024);
        let ws = WebSocketStream::from_raw_socket(hub, Role::Client, None).await;
        let mut browser = WebSocketStream::from_raw_socket(browser, Role::Server, None).await;
        let (ctrl, ctrl_rx) = mpsc::channel(8);
        let (tx, mut rx) = broadcast::channel(16);
        let task = tokio::spawn(run_cdp_loop(ws, ctrl_rx, tx, "session".into(), "tab".into(),
            CdpViewport::from_request(800,600,Some(2),Some(false)), None));
        next_command(&mut browser, "Page.captureScreenshot").await;
        let url = "https://example.com/attachment";
        ctrl.send(CdpControl::Navigate(WebCdpNavAction::Goto{url:url.into()})).await.unwrap();
        let nav = next_command(&mut browser,"Page.navigate").await;
        send_json(&mut browser,json!({"id":nav["id"],"result":{"frameId":"main","isDownload":true,"errorText":"net::ERR_ABORTED"}})).await;
        assert!(matches!(rx.recv().await.unwrap().event,Event::WebDownloadRequested{url:download_url,..} if download_url==url));
        // 同一个网页可以连续发起多个下载，不能被上一次下载状态吞掉。
        send_json(&mut browser,json!({"method":"Page.downloadWillBegin","params":{"url":"https://example.com/another","suggestedFilename":"another.zip"}})).await;
        assert!(matches!(rx.recv().await.unwrap().event,Event::WebDownloadRequested{file_name,..} if file_name=="another.zip"));
        ctrl.send(CdpControl::Navigate(WebCdpNavAction::Goto{url:"https://example.com/normal".into()})).await.unwrap();
        let nav = next_command(&mut browser,"Page.navigate").await;
        send_json(&mut browser,json!({"id":nav["id"],"result":{"frameId":"main"}})).await;
        let screenshot=next_command(&mut browser,"Page.captureScreenshot").await;
        send_json(&mut browser,json!({"id":screenshot["id"],"result":{"data":"normal-page-png"}})).await;
        assert_eq!(next_image(&mut rx).await,"normal-page-png");
        ctrl.send(CdpControl::Detach).await.unwrap();
        assert!(matches!(task.await.unwrap(), CdpLoopExit::Normal));
    }).await.unwrap();
}
