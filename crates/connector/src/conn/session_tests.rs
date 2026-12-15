//! 单连接定时与关闭行为回归。

use super::*;

#[test]
fn normal_idle_wait_does_not_trigger_a_second_heartbeat() {
    let start = (SystemTime::now(), Instant::now());
    let interval = Duration::from_secs(15);
    let elapsed = interval + Duration::from_millis(2);
    let idle = (start.0 + elapsed, start.1 + elapsed);
    assert!(!resumed(start, idle, interval));
    assert!(resumed(start, (idle.0 + elapsed, idle.1), interval));
    assert!(!resumed(idle, start, interval));
}

#[tokio::test]
async fn lost_session_discards_writer_backlog_instead_of_draining_it() {
    let (_, incoming) = mpsc::channel(1);
    let (outgoing, mut queue) = mpsc::channel(2);
    let (sent, mut received) = mpsc::channel(2);
    let writer = tokio::spawn(async move {
        while let Some(item) = queue.recv().await {
            let _ = sent.send(item).await;
        }
    });
    let io = ConnIo {
        incoming,
        outgoing,
        tasks: Some(ConnTasks {
            reader: tokio::spawn(std::future::pending()),
            writer,
        }),
    };
    let (reply, result) = oneshot::channel();
    let pending = Pending::from([(1, reply)]);
    assert!(io.outgoing.try_send(vec![1]).is_ok());
    let end = SessionEnd::Lost("断线".into());
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(biased; io.shutdown(&end, pending, "h"), async {
            assert!(matches!(result.await, Ok(Err(ConnectorError::Disconnected(_)))));
            assert!(received.is_closed(), "结算 RPC 前必须已经销毁写任务");
            assert_eq!(received.recv().await, None, "异常断连不能排空旧队列");
        });
    })
    .await
    .expect("写任务未按时退出");
}

#[test]
fn abandoned_attach_releases_its_ticket_but_not_a_newer_attach() {
    let slots = FrameSlots::default();
    let attach = mesh_protocol::Command::WebCdpAttach {
        tab_id: "tab".into(),
        session_id: "s".into(),
        ws_url: String::new(),
        max_width: 10,
        max_height: 10,
        device_scale_factor: None,
        mobile: None,
    };
    let frame = || EventEnvelope {
        seq: 0,
        ts: 1,
        session_id: Some("s".into()),
        event: Event::WebScreencastFrame {
            tab_id: "tab".into(),
            target_url: String::new(),
            title: String::new(),
            image_base64: "frame".into(),
            width: 10,
            height: 10,
        },
    };
    let (old, old_rx) = oneshot::channel();
    let (new, new_rx) = oneshot::channel();
    let mut pending = Pending::from([(1, old), (2, new)]);
    slots.command("h", 1, &attach);
    slots.command("h", 2, &attach);
    drop(old_rx);
    reap_abandoned(&mut pending, &slots, "h");
    assert_eq!(pending.len(), 1);
    let ticket = slots.offer("h", frame()).unwrap();
    drop(new_rx);
    reap_abandoned(&mut pending, &slots, "h");
    assert!(pending.is_empty());
    slots.release(ticket);
    assert!(slots.take().is_none());
    assert!(slots.offer("h", frame()).is_none());
}
