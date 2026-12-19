//! 心跳进展顺延、真实上线 RTT 窗口、在途静默复用、休眠滞留帧隔离与排空回收回归测试。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ClientFrame, Command, Reply, RpcResult, ServerFrame, ServerInfo};
use mesh_transport::{Channel, Dialer, Endpoint, TransportError};
use tokio::sync::{Mutex, Notify, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};

use crate::frames::FrameSlots;
use crate::traits::{ConnectionState, HubConfig, HubEvent, NetworkMode};

use super::super::beat::{
    Beat, PendingBeat, advance_beat_on_timeout, disarm_probe_race, send_heartbeat,
};
use super::super::io::{ConnIo, HeartbeatSlot, OutboundRpc, Pending, PendingWaiter};
use super::super::probe::spawn_drain_healthy_conn;
use super::super::{ConnArgs, ConnTiming, PendingRpc, SessionEnd, spawn_conn};

struct ProgressChannel {
    base: Instant,
    progress_us: Arc<AtomicU64>,
    sent: mpsc::UnboundedSender<ClientFrame>,
    inbound: Mutex<mpsc::UnboundedReceiver<ServerFrame>>,
    block_send: Mutex<Option<oneshot::Receiver<()>>>,
}

#[async_trait]
impl Channel for ProgressChannel {
    async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
        let frame: ClientFrame = serde_json::from_slice(&payload).expect("客户端帧解码");
        let is_req = matches!(frame, ClientFrame::Request { .. });
        let _ = self.sent.send(frame);
        if is_req && let Some(gate) = self.block_send.lock().await.take() {
            let _ = gate.await;
        }
        Ok(())
    }

    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        let mut rx = self.inbound.lock().await;
        match rx.recv().await {
            Some(frame) => Ok(Some(serde_json::to_vec(&frame).expect("编码"))),
            None => Ok(None),
        }
    }

    async fn close(&self) -> Result<(), TransportError> {
        Ok(())
    }

    fn peer_label(&self) -> String {
        "progress-test".into()
    }

    fn last_write_progress(&self) -> Option<Instant> {
        let us = self.progress_us.load(Ordering::Acquire);
        (us > 0).then(|| self.base + Duration::from_micros(us))
    }
}

struct SingleDialer(Mutex<Option<Box<dyn Channel>>>);

#[async_trait]
impl Dialer for SingleDialer {
    async fn connect(&self, _: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
        self.0
            .lock()
            .await
            .take()
            .ok_or_else(|| TransportError::Connect("通道已消耗".into()))
    }
}

#[tokio::test(start_paused = true)]
async fn continuous_chunk_progress_keeps_wait_ack_alive_beyond_multiple_intervals_and_uses_wire_rtt()
 {
    let base = Instant::now();
    let progress_us = Arc::new(AtomicU64::new(0));
    let (sent_tx, _sent_rx) = mpsc::unbounded_channel();
    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (gate_tx, gate_rx) = oneshot::channel();
    let ch = Box::new(ProgressChannel {
        base,
        progress_us: Arc::clone(&progress_us),
        sent: sent_tx,
        inbound: Mutex::new(in_rx),
        block_send: Mutex::new(Some(gate_rx)),
    });
    let io = ConnIo::start(ch, Arc::new(FrameSlots::default()), "h".into());

    // 先占用 writer 模拟持续分片大上传。
    let req = serde_json::to_vec(&ClientFrame::Request {
        id: 1,
        command: Command::ListLinks,
    })
    .expect("编码");
    io.outgoing
        .try_send(OutboundRpc {
            payload: req,
            deadline: Instant::now() + Duration::from_secs(120),
        })
        .expect("请求入队");
    tokio::task::yield_now().await;

    send_heartbeat(&io.heartbeat, 100, 1).expect("心跳入队");
    let hb_timeout = Duration::from_secs(15);
    let probe_limit = Duration::from_secs(4);
    let mut beat = Beat::Pending(PendingBeat {
        deadline: Instant::now() + hb_timeout,
        token_ts: 100,
        hb_seq: 1,
        sent_at: Instant::now(),
        progress_mark: Instant::now(),
        stalled_extended: false,
        wired: false,
        is_probe: false,
        race_at: None,
        fresh_after: None,
    });

    // 模拟 45s（3×心跳超时）健康分片上传：每 10s 推进一次分片写，绝不能在 30s 被误杀。
    for step in 1..=4 {
        tokio::time::advance(Duration::from_secs(10)).await;
        let us = u64::try_from(base.elapsed().as_micros()).unwrap_or(u64::MAX);
        progress_us.store(us, Ordering::Release);
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(
            advance_beat_on_timeout(&mut beat, &io, Instant::now(), hb_timeout, probe_limit)
                .is_ok(),
            "第 {step} 轮持续分片推进不应触发心跳超时"
        );
    }

    // 在 deadline 前 100ms 结束上传让心跳上线：必须按真实上线时刻重新给予完整 15s RTT 窗口。
    let Beat::Pending(PendingBeat {
        deadline,
        is_probe: false,
        ..
    }) = beat
    else {
        panic!("应仍处于常规心跳等待态");
    };
    let before_deadline = deadline.saturating_duration_since(Instant::now());
    tokio::time::advance(before_deadline.saturating_sub(Duration::from_millis(100))).await;
    let _ = gate_tx.send(());
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(100)).await;
    let wire_sent = io.hb_sent_at(1).expect("心跳应已上线");
    assert!(
        advance_beat_on_timeout(&mut beat, &io, Instant::now(), hb_timeout, probe_limit).is_ok(),
        "心跳刚上线 100ms 不得误判超时"
    );
    match beat {
        Beat::Pending(p) if !p.is_probe => {
            assert!(p.wired);
            assert_eq!(p.deadline, wire_sent + hb_timeout);
        }
        _ => panic!("应保持常规心跳等待态"),
    }

    // 满真实 RTT 窗口后仍无回执，立即判死。
    tokio::time::advance(hb_timeout).await;
    assert!(
        advance_beat_on_timeout(&mut beat, &io, Instant::now(), hb_timeout, probe_limit).is_err(),
        "上线满 RTT 窗口无回执必须判死"
    );
    io.shutdown(&SessionEnd::Cancelled, Pending::new(), "h")
        .await;
}

#[tokio::test(start_paused = true)]
async fn probe_dead_write_is_bounded_by_probe_limit_not_heartbeat_timeout() {
    let base = Instant::now();
    let progress_us = Arc::new(AtomicU64::new(0));
    let (sent_tx, _sent_rx) = mpsc::unbounded_channel();
    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (_gate_tx, gate_rx) = oneshot::channel();
    let ch = Box::new(ProgressChannel {
        base,
        progress_us,
        sent: sent_tx,
        inbound: Mutex::new(in_rx),
        block_send: Mutex::new(Some(gate_rx)),
    });
    let io = ConnIo::start(ch, Arc::new(FrameSlots::default()), "h".into());

    let req = serde_json::to_vec(&ClientFrame::Request {
        id: 1,
        command: Command::ListLinks,
    })
    .expect("编码");
    io.outgoing
        .try_send(OutboundRpc {
            payload: req,
            deadline: Instant::now() + Duration::from_secs(30),
        })
        .expect("请求入队");
    tokio::task::yield_now().await;

    send_heartbeat(&io.heartbeat, 200, 1).expect("探活心跳入队");
    let hb_timeout = Duration::from_secs(15);
    let probe_limit = Duration::from_secs(4);
    let start = Instant::now();
    let mut beat = Beat::Pending(PendingBeat {
        deadline: start + probe_limit,
        token_ts: 200,
        hb_seq: 1,
        sent_at: start,
        progress_mark: start,
        stalled_extended: false,
        wired: false,
        is_probe: true,
        race_at: None,
        fresh_after: None,
    });

    // 第 4s 触发唯一一次按 probe_limit(4s) 顺延至第 8s（绝不是 4s + 15s = 19s）。
    tokio::time::advance(probe_limit).await;
    assert!(
        advance_beat_on_timeout(&mut beat, &io, Instant::now(), hb_timeout, probe_limit).is_ok()
    );
    let Beat::Pending(PendingBeat {
        deadline,
        is_probe: true,
        ..
    }) = beat
    else {
        panic!("应仍处于探活态");
    };
    assert_eq!(deadline, start + probe_limit * 2);

    // 第 8s 仍无写进展即判死。
    tokio::time::advance(probe_limit).await;
    assert!(
        advance_beat_on_timeout(&mut beat, &io, Instant::now(), hb_timeout, probe_limit).is_err()
    );
    io.shutdown(&SessionEnd::Cancelled, Pending::new(), "h")
        .await;
}

#[test]
fn heartbeat_slot_coalesces_repeated_wakes_without_full_error() {
    let slot = HeartbeatSlot::default();
    for seq in 1..=16 {
        assert!(send_heartbeat(&slot, seq as i64, seq).is_ok());
    }
    slot.close();
    assert!(send_heartbeat(&slot, 17, 17).is_err());
}

#[tokio::test(start_paused = true)]
async fn wake_from_sleep_ignores_stale_buffered_frame_for_disarm() {
    let before_sleep = Instant::now();
    tokio::time::advance(Duration::from_millis(50)).await;
    let probe_started = Instant::now();
    let mut beat = Beat::Pending(PendingBeat {
        deadline: probe_started + Duration::from_secs(4),
        token_ts: 99,
        hb_seq: 2,
        sent_at: probe_started,
        progress_mark: probe_started,
        stalled_extended: false,
        wired: false,
        is_probe: true,
        race_at: Some(probe_started + Duration::from_millis(250)),
        fresh_after: Some(probe_started),
    });
    let mut replacement = None;

    // 唤醒当轮（allow_disarm = false）或休眠前滞留帧（received_at <= probe_started）均不得撤防。
    disarm_probe_race(&mut beat, &mut replacement, probe_started, false);
    assert!(matches!(
        beat,
        Beat::Pending(PendingBeat {
            is_probe: true,
            race_at: Some(_),
            ..
        })
    ));
    disarm_probe_race(&mut beat, &mut replacement, before_sleep, true);
    assert!(matches!(
        beat,
        Beat::Pending(PendingBeat {
            is_probe: true,
            race_at: Some(_),
            ..
        })
    ));

    // 休眠后新到达的确认帧允许撤防。
    tokio::time::advance(Duration::from_millis(10)).await;
    disarm_probe_race(&mut beat, &mut replacement, Instant::now(), true);
    assert!(matches!(
        beat,
        Beat::Pending(PendingBeat {
            is_probe: true,
            race_at: None,
            ..
        })
    ));
}

#[tokio::test(start_paused = true)]
async fn inflight_silent_check_reuses_wait_ack_token_without_dropping_ack() {
    let base = Instant::now();
    let (sent_tx, mut sent_rx) = mpsc::unbounded_channel();
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let ch = Box::new(ProgressChannel {
        base,
        progress_us: Arc::new(AtomicU64::new(0)),
        sent: sent_tx,
        inbound: Mutex::new(in_rx),
        block_send: Mutex::new(None),
    });
    let (events_tx, mut events_rx) = broadcast::channel(32);
    let (state_tx, state_rx) = watch::channel((ConnectionState::Connecting, 0));
    let (rpc_tx, rpc_rx) = mpsc::channel(8);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (_wake_tx, wake_rx) = watch::channel(0u64);
    let active_gens = Arc::new(std::sync::Mutex::new(std::collections::HashMap::from([(
        "h-reuse".to_owned(),
        1u64,
    )])));
    let timing = ConnTiming {
        heartbeat_interval: Duration::from_millis(100),
        heartbeat_timeout: Duration::from_secs(5),
        probe_timeout: Duration::from_millis(300),
        inflight_silent_check: Duration::from_millis(60),
        inflight_probe_cooldown: Duration::from_secs(5),
        ..ConnTiming::default()
    };
    let join = spawn_conn(
        ConnArgs {
            config: HubConfig {
                hub_id: "h-reuse".into(),
                name: "Hub".into(),
                lan_urls: vec!["ws://127.0.0.1:1/ws".into()],
                relay_url: None,
                hub_pub_key: Some("pk".into()),
                token: Some("tok".into()),
                network_mode: NetworkMode::LanOnly,
            },
            dialer: Arc::new(SingleDialer(Mutex::new(Some(ch)))),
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
            node_id: "h-reuse".into(),
            name: "Hub".into(),
            version: "0.8.0".into(),
            platform: "macos".into(),
            data_dir: "/tmp".into(),
            log_path: "/tmp/h.log".into(),
        },
        latest_seq: 1,
        link: None,
    });
    // 消耗首次自动心跳进入 Idle。
    let Some(ClientFrame::Heartbeat { ts: hb0 }) = sent_rx.recv().await else {
        panic!("预期首次心跳");
    };
    let _ = in_tx.send(ServerFrame::HeartbeatAck { ts: hb0 });
    while !matches!(
        events_rx.recv().await,
        Ok(HubEvent::StateChanged {
            state: ConnectionState::Connected {
                latency_ms: Some(_),
                ..
            },
            ..
        })
    ) {}
    let epoch = state_rx.borrow().1;

    // 提交 RPC，先让 100ms 常规心跳发出进入 WaitAck，再过 60ms 触发 inflight_silent_check。
    let (reply_tx, reply_rx) = oneshot::channel();
    tokio::time::advance(Duration::from_millis(80)).await;
    rpc_tx
        .send(PendingRpc {
            session_epoch: epoch,
            command: Command::ListLinks,
            deadline: Instant::now() + Duration::from_secs(5),
            reply_tx,
        })
        .await
        .expect("提交 RPC");
    let Some(ClientFrame::Request { id, .. }) = sent_rx.recv().await else {
        panic!("预期 RPC 请求");
    };
    // 推进 25ms 触发常规心跳（进入 WaitAck），暂不回 Ack。
    tokio::time::advance(Duration::from_millis(25)).await;
    let Some(ClientFrame::Heartbeat { ts: wait_ts }) = sent_rx.recv().await else {
        panic!("预期常规心跳");
    };
    // 再推进 70ms 触发 inflight_silent_check：必须复用 wait_ts，不再发第二条心跳。
    tokio::time::advance(Duration::from_millis(70)).await;
    assert!(
        sent_rx.try_recv().is_err(),
        "复用在途 WaitAck 时不得重发新心跳覆写令牌"
    );

    // 此时旧 WaitAck 的回执到达必须被接受并保持连接健康，超过 probe_timeout(300ms) 不得断连。
    let _ = in_tx.send(ServerFrame::HeartbeatAck { ts: wait_ts });
    tokio::time::advance(Duration::from_millis(50)).await;
    let _ = in_tx.send(ServerFrame::Response {
        id,
        result: RpcResult::Ok(Box::new(Reply::Links { links: vec![] })),
    });
    assert!(matches!(reply_rx.await, Ok(Ok(Reply::Links { .. }))));
    assert!(matches!(
        state_rx.borrow().0,
        ConnectionState::Connected { .. }
    ));

    let _ = cancel_tx.send(true);
    let _ = join.await;
}

#[tokio::test]
async fn drain_healthy_conn_reaps_abandoned_waiter_before_timeout() {
    let base = Instant::now();
    let (sent_tx, _sent_rx) = mpsc::unbounded_channel();
    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let closed = Arc::new(Notify::new());
    struct CloseNotifyChannel {
        inner: ProgressChannel,
        closed: Arc<Notify>,
    }
    #[async_trait]
    impl Channel for CloseNotifyChannel {
        async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
            self.inner.send(payload).await
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
            self.inner.recv().await
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.closed.notify_one();
            Ok(())
        }
        fn peer_label(&self) -> String {
            "drain-test".into()
        }
    }
    let ch = Box::new(CloseNotifyChannel {
        inner: ProgressChannel {
            base,
            progress_us: Arc::new(AtomicU64::new(0)),
            sent: sent_tx,
            inbound: Mutex::new(in_rx),
            block_send: Mutex::new(None),
        },
        closed: Arc::clone(&closed),
    });
    let frames = Arc::new(FrameSlots::default());
    let io = ConnIo::start(ch, Arc::clone(&frames), "h-drain".into());
    let (tx, rx) = oneshot::channel();
    let pending = Pending::from([(
        7,
        PendingWaiter {
            reply_tx: tx,
            submitted_at: Instant::now(),
        },
    )]);
    let mut drain_tasks = JoinSet::new();
    let started = Instant::now();
    spawn_drain_healthy_conn(
        &mut drain_tasks,
        io,
        pending,
        frames,
        "h-drain".into(),
        Duration::from_secs(30),
    );
    // 立即丢弃调用方接收端，排空任务应通过定时 reap_abandoned 很快退出，而非拖满 30s。
    drop(rx);
    timeout(Duration::from_secs(2), async {
        drain_tasks.join_next().await;
    })
    .await
    .expect("放弃的在途请求应触发排空任务提前退出");
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test(start_paused = true)]
async fn stuck_heartbeat_send_itself_times_out_at_deadline_without_doubling() {
    struct BlockHeartbeatChannel {
        sent: mpsc::UnboundedSender<ClientFrame>,
        inbound: Mutex<mpsc::UnboundedReceiver<ServerFrame>>,
        gate: Mutex<Option<oneshot::Receiver<()>>>,
    }
    #[async_trait]
    impl Channel for BlockHeartbeatChannel {
        async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
            let frame: ClientFrame = serde_json::from_slice(&payload).expect("解码");
            let is_hb = matches!(frame, ClientFrame::Heartbeat { .. });
            let _ = self.sent.send(frame);
            if is_hb && let Some(rx) = self.gate.lock().await.take() {
                let _ = rx.await;
            }
            Ok(())
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
            let mut rx = self.inbound.lock().await;
            match rx.recv().await {
                Some(f) => Ok(Some(serde_json::to_vec(&f).expect("编码"))),
                None => Ok(None),
            }
        }
        async fn close(&self) -> Result<(), TransportError> {
            Ok(())
        }
        fn peer_label(&self) -> String {
            "hb-block".into()
        }
    }

    let (sent_tx, mut sent_rx) = mpsc::unbounded_channel();
    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (_gate_tx, gate_rx) = oneshot::channel();
    let ch = Box::new(BlockHeartbeatChannel {
        sent: sent_tx,
        inbound: Mutex::new(in_rx),
        gate: Mutex::new(Some(gate_rx)),
    });
    let io = ConnIo::start(ch, Arc::new(FrameSlots::default()), "h-hb".into());
    send_heartbeat(&io.heartbeat, 300, 1).expect("心跳入队");
    assert!(matches!(
        sent_rx.recv().await,
        Some(ClientFrame::Heartbeat { .. })
    ));
    tokio::task::yield_now().await;
    assert!(io.is_writing_hb(1), "心跳本身应处于底层发送中");

    let hb_timeout = Duration::from_secs(15);
    let probe_limit = Duration::from_secs(4);
    let start = Instant::now();
    let mut beat = Beat::Pending(PendingBeat {
        deadline: start + probe_limit,
        token_ts: 300,
        hb_seq: 1,
        sent_at: start,
        progress_mark: start,
        stalled_extended: false,
        wired: false,
        is_probe: true,
        race_at: None,
        fresh_after: None,
    });
    tokio::time::advance(probe_limit).await;
    assert!(
        advance_beat_on_timeout(&mut beat, &io, Instant::now(), hb_timeout, probe_limit).is_err(),
        "心跳本身卡在发送时必须在 deadline 准时判死，不得顺延翻倍"
    );
    io.shutdown(&SessionEnd::Cancelled, Pending::new(), "h-hb")
        .await;
}
