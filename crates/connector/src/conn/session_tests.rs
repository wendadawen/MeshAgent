//! 单连接定时与关闭行为回归。

use std::sync::atomic::AtomicU64;
use std::time::{Duration, SystemTime};

use mesh_protocol::{Event, EventEnvelope};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::super::beat::{reap_abandoned, resumed};
use super::super::io::{
    ConnIo, ConnTasks, HeartbeatSlot, OutboundHeartbeat, OutboundRpc, Pending, PendingWaiter,
};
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
    let heartbeat = Arc::new(HeartbeatSlot::default());
    let (outgoing, mut queue) = mpsc::channel::<OutboundRpc>(2);
    let (sent, mut received) = mpsc::channel(2);
    let writer = tokio::spawn(async move {
        while let Some(item) = queue.recv().await {
            let _ = sent.send(item.payload).await;
        }
    });
    let io = ConnIo {
        incoming,
        heartbeat,
        outgoing,
        base: Instant::now(),
        channel: None,
        sent_hb_seq: Arc::new(AtomicU64::new(0)),
        sent_hb_at_us: Arc::new(AtomicU64::new(0)),
        writing_hb_seq: Arc::new(AtomicU64::new(0)),
        write_started_us: Arc::new(AtomicU64::new(0)),
        last_write_progress_us: Arc::new(AtomicU64::new(0)),
        frame_gen: Arc::new(AtomicU64::new(0)),
        tasks: Some(ConnTasks {
            reader: tokio::spawn(std::future::pending()),
            writer,
        }),
    };
    let (reply, result) = oneshot::channel();
    let pending = Pending::from([(
        1,
        PendingWaiter {
            reply_tx: reply,
            submitted_at: Instant::now(),
        },
    )]);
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
    let now = Instant::now();
    let mut pending = Pending::from([
        (
            1,
            PendingWaiter {
                reply_tx: old,
                submitted_at: now,
            },
        ),
        (
            2,
            PendingWaiter {
                reply_tx: new,
                submitted_at: now,
            },
        ),
    ]);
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
    io.heartbeat
        .push(OutboundHeartbeat {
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
    assert!(io.hb_sent_at(1).is_some());
    io.shutdown(&SessionEnd::Cancelled, Pending::new(), "h")
        .await;
}

#[test]
fn inflight_silent_check_waits_after_rpc_submission_not_zero_ms() {
    use super::super::ConnTiming;
    use super::super::beat::{Beat, next_inflight_check_at};

    let timing = ConnTiming::default();
    let t0 = Instant::now();
    let submitted = t0 + Duration::from_secs(10);
    let (tx1, _rx1) = oneshot::channel();
    let (tx2, _rx2) = oneshot::channel();
    let pending = Pending::from([
        (
            1,
            PendingWaiter {
                reply_tx: tx1,
                submitted_at: submitted,
            },
        ),
        (
            2,
            PendingWaiter {
                reply_tx: tx2,
                submitted_at: submitted + Duration::from_secs(1),
            },
        ),
    ]);
    let beat = Beat::Idle {
        next: submitted + timing.heartbeat_interval,
    };

    // 空闲 10s 后新发 RPC：静默检查必须从提交时刻起算，绝不能按 t0 + 2s 在 0ms 误触发。
    assert_eq!(
        next_inflight_check_at(&pending, &beat, t0, None, &timing),
        Some(submitted + timing.inflight_silent_check)
    );
    // 若提交后有下行帧晚于提交时刻，则顺延至最新下行时刻 + 静默阈值。
    let inbound = submitted + Duration::from_secs(1);
    assert_eq!(
        next_inflight_check_at(&pending, &beat, inbound, None, &timing),
        Some(inbound + timing.inflight_silent_check)
    );
}

#[tokio::test(start_paused = true)]
async fn probe_extends_deadline_when_writer_is_busy_with_large_upload() {
    use async_trait::async_trait;
    use mesh_protocol::{Command, Reply, ServerInfo};
    use mesh_transport::{Channel, Dialer, Endpoint, TransportError};
    use tokio::sync::{Notify, broadcast, watch};

    use super::super::{ConnArgs, ConnTiming, PendingRpc, spawn_conn};
    use crate::traits::{ConnectionState, HubConfig, HubEvent, NetworkMode};

    struct SlowUploadChannel {
        sent: mpsc::UnboundedSender<ClientFrame>,
        inbound: tokio::sync::Mutex<mpsc::UnboundedReceiver<ServerFrame>>,
        upload_started: Arc<Notify>,
        upload_gate: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
    }

    #[async_trait]
    impl Channel for SlowUploadChannel {
        async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
            let frame: ClientFrame = serde_json::from_slice(&payload).expect("decode client");
            let is_req = matches!(frame, ClientFrame::Request { .. });
            let _ = self.sent.send(frame);
            if is_req && let Some(gate) = self.upload_gate.lock().await.take() {
                self.upload_started.notify_one();
                let _ = gate.await;
            }
            Ok(())
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
            Ok(self
                .inbound
                .lock()
                .await
                .recv()
                .await
                .map(|f| serde_json::to_vec(&f).expect("encode server")))
        }
        async fn close(&self) -> Result<(), TransportError> {
            Ok(())
        }
        fn peer_label(&self) -> String {
            "slow-upload".into()
        }
    }

    struct SingleDialer(tokio::sync::Mutex<Option<Box<dyn Channel>>>);
    #[async_trait]
    impl Dialer for SingleDialer {
        async fn connect(&self, _: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            self.0
                .lock()
                .await
                .take()
                .ok_or_else(|| TransportError::Io("exhausted".into()))
        }
    }

    let (sent_tx, mut sent_rx) = mpsc::unbounded_channel();
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let upload_started = Arc::new(Notify::new());
    let (gate_tx, gate_rx) = oneshot::channel();
    let ch = Box::new(SlowUploadChannel {
        sent: sent_tx,
        inbound: tokio::sync::Mutex::new(in_rx),
        upload_started: Arc::clone(&upload_started),
        upload_gate: tokio::sync::Mutex::new(Some(gate_rx)),
    });
    let (events_tx, mut events_rx) = broadcast::channel(32);
    let (state_tx, state_rx) = watch::channel((ConnectionState::Connecting, 0));
    let (rpc_tx, rpc_rx) = mpsc::channel(8);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (_wake_tx, wake_rx) = watch::channel(0u64);
    let active_gens = Arc::new(std::sync::Mutex::new(std::collections::HashMap::from([(
        "h-up".to_owned(),
        1u64,
    )])));
    let timing = ConnTiming {
        heartbeat_interval: Duration::from_secs(60),
        heartbeat_timeout: Duration::from_secs(2),
        probe_timeout: Duration::from_millis(50),
        inflight_silent_check: Duration::from_millis(30),
        inflight_probe_cooldown: Duration::from_millis(500),
        ..ConnTiming::default()
    };
    let join = spawn_conn(
        ConnArgs {
            config: HubConfig {
                hub_id: "h-up".into(),
                name: "Hub".into(),
                lan_urls: vec!["ws://127.0.0.1:1/ws".into()],
                relay_url: None,
                hub_pub_key: Some("pk".into()),
                token: Some("tok".into()),
                network_mode: NetworkMode::LanOnly,
            },
            dialer: Arc::new(SingleDialer(tokio::sync::Mutex::new(Some(ch)))),
            events_tx,
            frames: Arc::new(FrameSlots::default()),
            cursors: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            active_gens,
            conn_gen: 1,
            initial_seq: 0,
            initial_synced: false,
            timing,
        },
        state_tx,
        rpc_rx,
        cancel_rx,
        wake_rx,
    );

    assert!(matches!(
        sent_rx.recv().await,
        Some(ClientFrame::Hello { .. })
    ));
    let _ = in_tx.send(ServerFrame::Welcome {
        protocol_version: mesh_protocol::PROTOCOL_VERSION,
        server: ServerInfo {
            node_id: "h-up".into(),
            name: "Hub".into(),
            version: "0.8.0".into(),
            platform: "macos".into(),
            data_dir: "/tmp".into(),
            log_path: "/tmp/h.log".into(),
        },
        latest_seq: 1,
        link: None,
    });
    let Some(ClientFrame::Heartbeat { ts }) = sent_rx.recv().await else {
        panic!("预期首次心跳");
    };
    let _ = in_tx.send(ServerFrame::HeartbeatAck { ts });
    loop {
        if let Ok(HubEvent::StateChanged {
            state:
                ConnectionState::Connected {
                    latency_ms: Some(_),
                    ..
                },
            ..
        }) = events_rx.recv().await
        {
            break;
        }
    }
    let epoch = state_rx.borrow().1;

    // 空闲超过 inflight_silent_check（100ms > 30ms）后再发大上传，0ms 不得立刻误触发探活。
    tokio::time::advance(Duration::from_millis(100)).await;
    let (reply_tx, reply_rx) = oneshot::channel();
    rpc_tx
        .send(PendingRpc {
            session_epoch: epoch,
            command: Command::ListLinks,
            deadline: Instant::now() + Duration::from_secs(10),
            reply_tx,
        })
        .await
        .expect("提交大上传 RPC");
    upload_started.notified().await;
    let Some(ClientFrame::Request { id, .. }) = sent_rx.recv().await else {
        panic!("预期大上传请求");
    };

    // 推进超过 30ms 静默阈值进入 Beat::Probe，再推进 70ms 超过 50ms probe_timeout：
    // 因写端正在发送大消息（sent_hb_seq < hb_seq），必须顺延探活截止而非误杀断连。
    tokio::time::advance(Duration::from_millis(40)).await;
    tokio::time::advance(Duration::from_millis(70)).await;
    assert!(
        matches!(state_rx.borrow().0, ConnectionState::Connected { .. }),
        "健康大上传期间 Beat::Probe 不得误杀连接"
    );

    // 放行大上传后，排队中的探活心跳应立即写出并成功回包，RPC 正常完成。
    let _ = gate_tx.send(());
    let Some(ClientFrame::Heartbeat { ts: probe_ts }) = sent_rx.recv().await else {
        panic!("大上传结束后应写出排队中的探活心跳");
    };
    let _ = in_tx.send(ServerFrame::HeartbeatAck { ts: probe_ts });
    let _ = in_tx.send(ServerFrame::Response {
        id,
        result: RpcResult::Ok(Box::new(Reply::Links { links: vec![] })),
    });
    assert!(matches!(reply_rx.await, Ok(Ok(Reply::Links { .. }))));

    let _ = cancel_tx.send(true);
    let _ = join.await;
}
