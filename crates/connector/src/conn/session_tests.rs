//! 单连接定时与关闭行为回归。

use std::sync::atomic::AtomicU64;
use std::time::{Duration, SystemTime};

use mesh_protocol::{Event, EventEnvelope};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::super::beat::{reap_abandoned, resumed};
use super::super::io::{ConnIo, ConnTasks, OutboundHeartbeat, OutboundRpc, Pending};
use super::*;
use crate::frames::FrameSlots;
use crate::traits::ConnectorError;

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
    let (heartbeat_tx, _hb_rx) = mpsc::channel(2);
    let (outgoing, mut queue) = mpsc::channel::<OutboundRpc>(2);
    let (sent, mut received) = mpsc::channel(2);
    let writer = tokio::spawn(async move {
        while let Some(item) = queue.recv().await {
            let _ = sent.send(item.payload).await;
        }
    });
    let io = ConnIo {
        incoming,
        heartbeat_tx,
        outgoing,
        sent_hb_seq: Arc::new(AtomicU64::new(0)),
        tasks: Some(ConnTasks {
            reader: tokio::spawn(std::future::pending()),
            writer,
        }),
    };
    let (reply, result) = oneshot::channel();
    let pending = Pending::from([(1, reply)]);
    assert!(
        io.outgoing
            .try_send(OutboundRpc {
                payload: vec![1],
                deadline: Instant::now() + Duration::from_secs(5),
            })
            .is_ok()
    );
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
            frame_id: None,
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

#[tokio::test]
async fn writer_skips_expired_rpc_and_prioritizes_heartbeat() {
    use async_trait::async_trait;
    use mesh_transport::{Channel, TransportError};

    struct RecordChannel {
        sent: mpsc::UnboundedSender<Vec<u8>>,
        block_first: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
    }

    #[async_trait]
    impl Channel for RecordChannel {
        async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
            let _ = self.sent.send(payload);
            if let Some(gate) = self.block_first.lock().await.take() {
                let _ = gate.await;
            }
            Ok(())
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
            std::future::pending().await
        }
        async fn close(&self) -> Result<(), TransportError> {
            Ok(())
        }
        fn peer_label(&self) -> String {
            "test".into()
        }
    }

    let (sent_tx, mut sent_rx) = mpsc::unbounded_channel();
    let (gate_tx, gate_rx) = oneshot::channel();
    let ch = Box::new(RecordChannel {
        sent: sent_tx,
        block_first: tokio::sync::Mutex::new(Some(gate_rx)),
    });
    let io = ConnIo::start(ch, Arc::new(FrameSlots::default()), "h".into());

    // 先压入一条慢消息占住 writer，再压入一条已过期 RPC 与一条心跳。
    io.outgoing
        .try_send(OutboundRpc {
            payload: b"first".to_vec(),
            deadline: Instant::now() + Duration::from_secs(5),
        })
        .expect("首帧入队");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), sent_rx.recv())
            .await
            .expect("等待首帧")
            .as_deref(),
        Some(&b"first"[..])
    );

    io.outgoing
        .try_send(OutboundRpc {
            payload: b"expired".to_vec(),
            deadline: Instant::now() - Duration::from_millis(1),
        })
        .expect("过期帧入队");
    io.outgoing
        .try_send(OutboundRpc {
            payload: b"fresh".to_vec(),
            deadline: Instant::now() + Duration::from_secs(5),
        })
        .expect("新鲜帧入队");
    io.heartbeat_tx
        .try_send(OutboundHeartbeat {
            seq: 1,
            payload: b"hb".to_vec(),
        })
        .expect("心跳入队");

    // 放行首帧后：心跳必须先于 fresh 发出，且 expired 必须被彻底跳过。
    let _ = gate_tx.send(());
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), sent_rx.recv())
            .await
            .expect("心跳应优先")
            .as_deref(),
        Some(&b"hb"[..])
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), sent_rx.recv())
            .await
            .expect("新鲜 RPC 应送达")
            .as_deref(),
        Some(&b"fresh"[..])
    );
    assert_eq!(io.sent_hb_seq(), 1);
    io.shutdown(&SessionEnd::Cancelled, Pending::new(), "h")
        .await;
}
