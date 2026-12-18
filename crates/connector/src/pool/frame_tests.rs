//! 回环验证入站读任务与实际 HubPool 广播：画面只进最新槽，控制事件保序可见。
use super::*;

fn web(event: Event) -> ServerFrame {
    ServerFrame::Event {
        envelope: EventEnvelope {
            seq: 0,
            ts: 0,
            session_id: Some("s".into()),
            event,
        },
    }
}
fn image(n: usize) -> ServerFrame {
    web(Event::WebScreencastFrame {
        tab_id: "tab".into(),
        target_url: String::new(),
        title: String::new(),
        image_base64: n.to_string(),
        width: 1,
        height: 1,
        frame_id: None,
    })
}
async fn reply_after(ch: &dyn Channel, frames: Vec<ServerFrame>) {
    loop {
        match read_frame(ch).await {
            ClientFrame::Heartbeat { ts } => {
                write_frame(ch, &ServerFrame::HeartbeatAck { ts }).await
            }
            ClientFrame::Request { id, .. } => {
                for frame in frames {
                    write_frame(ch, &frame).await;
                }
                write_frame(
                    ch,
                    &ServerFrame::Response {
                        id,
                        result: RpcResult::Ok(Box::new(Reply::Ok)),
                    },
                )
                .await;
                break;
            }
            ClientFrame::Hello { .. } => unreachable!(),
        }
    }
}
#[tokio::test]
async fn preview_skips_broadcast_even_before_attach_response_and_disconnect_clears_it() {
    let kp = Arc::new(NoiseKeypair::generate().unwrap());
    let key = kp.public_base64();
    let listener = LanListener::bind("127.0.0.1:0", kp).await.unwrap();
    let pool = HubPool::new(Arc::new(MeshDialer));
    let mut notifications = pool.subscribe();
    pool.connect(HubConfig {
        hub_id: "h".into(),
        name: "本机".into(),
        lan_urls: vec![format!("ws://{}", listener.local_addr())],
        relay_url: None,
        hub_pub_key: Some(key),
        token: Some("tok".into()),
        network_mode: Default::default(),
    })
    .await
    .unwrap();
    let ch = timeout(Duration::from_secs(3), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let ch = ch.as_ref();
    assert!(matches!(read_frame(ch).await, ClientFrame::Hello { .. }));
    write_frame(
        ch,
        &ServerFrame::Welcome {
            protocol_version: PROTOCOL_VERSION,
            server: server_info(),
            latest_seq: 0,
            link: None,
        },
    )
    .await;
    let attach = Command::WebCdpAttach {
        session_id: "s".into(),
        tab_id: "tab".into(),
        ws_url: String::new(),
        max_width: 1,
        max_height: 1,
        device_scale_factor: None,
        mobile: None,
    };
    let changed = web(Event::WebTargetsChanged {
        owner_id: "s".into(),
        active_target_id: Some("page".into()),
    });
    let mut burst = vec![image(0), changed];
    burst.extend((1..=100).map(image));
    let (reply, ()) = tokio::join!(pool.send_command("h", attach), reply_after(ch, burst));
    assert_eq!(reply.unwrap(), Reply::Ok);
    let (hub, envelope) = timeout(Duration::from_secs(2), pool.frames.recv())
        .await
        .unwrap();
    assert_eq!(hub, "h");
    assert_eq!(ServerFrame::Event { envelope }, image(100));
    let failure = web(Event::WebPreviewFailed {
        tab_id: "tab".into(),
        detail: "中断".into(),
    });
    let (reply, ()) = tokio::join!(
        pool.send_command("h", Command::ListLinks),
        reply_after(ch, vec![image(101), failure, image(102)])
    );
    assert_eq!(reply.unwrap(), Reply::Ok);
    let mut controls = Vec::new();
    while let Ok(event) = notifications.try_recv() {
        if let HubEvent::Envelope { envelope, .. } = event {
            controls.push(envelope.event);
        }
    }
    assert!(matches!(
        controls.as_slice(),
        [
            Event::WebTargetsChanged { .. },
            Event::WebPreviewFailed { .. }
        ]
    ));
    assert!(pool.frames.take().is_none());
    pool.disconnect("h").await.unwrap();
}
