//! 回环验证入站读任务与实际 HubPool 广播：画面只进最新槽，控制事件保序可见。
use super::{
    Arc, Channel, ClientFrame, Command, ConnectionState, Duration, Event, EventEnvelope, HubConfig,
    HubEvent, HubPool, LanListener, Listener, MeshDialer, NoiseKeypair, PROTOCOL_VERSION, Reply,
    RpcResult, ServerFrame, ServerInfo, broadcast, next_event, read_frame, server_info, timeout,
    write_frame,
};

pub(super) async fn local_hub(hub_id: &str, name: &str) -> (LanListener, HubConfig) {
    let keys = Arc::new(NoiseKeypair::generate().expect("生成密钥"));
    let key = keys.public_base64();
    let listener = LanListener::bind("127.0.0.1:0", keys).await.expect("监听");
    let config = HubConfig {
        hub_id: hub_id.into(),
        name: name.into(),
        lan_urls: vec![format!("ws://{}", listener.local_addr())],
        relay_url: None,
        hub_pub_key: Some(key),
        token: Some("tok".into()),
        network_mode: crate::traits::NetworkMode::LanOnly,
    };
    (listener, config)
}

pub(super) async fn accept_hello(listener: &LanListener) -> Box<dyn Channel> {
    let ch = timeout(Duration::from_secs(2), listener.accept())
        .await
        .expect("等待连接超时")
        .expect("接入");
    assert!(matches!(
        read_frame(ch.as_ref()).await,
        ClientFrame::Hello { .. }
    ));
    ch
}

pub(super) fn welcome(node_id: &str, latest_seq: u64) -> ServerFrame {
    ServerFrame::Welcome {
        protocol_version: PROTOCOL_VERSION,
        server: ServerInfo {
            node_id: node_id.into(),
            ..server_info()
        },
        latest_seq,
        link: None,
    }
}

pub(super) async fn wait_event(
    rx: &mut broadcast::Receiver<HubEvent>,
    pred: impl Fn(&HubEvent) -> bool,
) {
    timeout(Duration::from_secs(2), async {
        while !pred(&next_event(rx).await) {}
    })
    .await
    .expect("等待连接状态超时");
}

pub(super) async fn wait_connected(rx: &mut broadcast::Receiver<HubEvent>) {
    wait_event(rx, |ev| {
        matches!(
            ev,
            HubEvent::StateChanged {
                state: ConnectionState::Connected { .. },
                ..
            }
        )
    })
    .await;
}

pub(super) async fn wait_reconnecting(rx: &mut broadcast::Receiver<HubEvent>, expected: u32) {
    wait_event(rx, |ev| {
        matches!(
            ev,
            HubEvent::StateChanged {
                state: ConnectionState::Reconnecting { attempt },
                ..
            } if *attempt == expected
        )
    })
    .await;
}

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
    let (listener, config) = local_hub("h", "本机").await;
    let pool = HubPool::new(Arc::new(MeshDialer));
    let mut notifications = pool.subscribe();
    pool.connect(config).await.unwrap();
    let ch = accept_hello(&listener).await;
    let ch = ch.as_ref();
    write_frame(ch, &welcome("node-1", 0)).await;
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
