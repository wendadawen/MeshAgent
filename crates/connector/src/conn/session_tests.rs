//! 单连接定时与关闭行为回归。

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, SystemTime};

use mesh_protocol::{Event, EventEnvelope};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::super::beat::resumed;
use super::super::io::{
    ConnIo, ConnTasks, HeartbeatSlot, OutboundHeartbeat, OutboundRpc, Pending, PendingWaiter,
};
use super::*;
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
        tasks: Some(ConnTasks {
            reader: tokio::spawn(std::future::pending()),
            writer,
        }),
    };
    let (reply, result) = oneshot::channel();
    let pending = Pending::from([(
        1,
        PendingWaiter {
            retry: None,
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

#[tokio::test]
async fn writer_skips_expired_rpc_and_prioritizes_heartbeat() {
    use crate::conn::test_harness::{SendGateMode, mock_pair};

    let (gate_tx, gate_rx) = oneshot::channel();
    let (ch, mut peer) = mock_pair("test");
    let ch = Box::new(ch.with_send_gate(SendGateMode::Any, gate_rx, None));
    let io = ConnIo::start(ch);

    // 先压入一条慢消息占住 writer，再压入一条已过期 RPC 与一条心跳。
    io.outgoing
        .try_send(OutboundRpc {
            payload: b"first".to_vec(),
            deadline: Instant::now() + Duration::from_secs(5),
        })
        .expect("首帧入队");
    assert_eq!(peer.next_raw().await, b"first");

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
    assert_eq!(peer.next_raw().await, b"hb");
    assert_eq!(peer.next_raw().await, b"fresh");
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
                retry: None,
                reply_tx: tx1,
                submitted_at: submitted,
            },
        ),
        (
            2,
            PendingWaiter {
                retry: None,
                reply_tx: tx2,
                submitted_at: submitted + Duration::from_secs(1),
            },
        ),
    ]);
    let beat = Beat::Idle(submitted + timing.heartbeat_interval);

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
    use mesh_protocol::{Command, Reply};
    use tokio::sync::Notify;

    use super::super::ConnTiming;
    use crate::conn::test_harness::{
        ScriptedDialer, SendGateMode, TestConn, connect_and_ack, empty_links_response, lan_config,
        mock_pair, spawn_test_conn, submit_rpc,
    };
    use crate::traits::ConnectionState;

    let upload_started = Arc::new(Notify::new());
    let (gate_tx, gate_rx) = oneshot::channel();
    let (ch, mut peer) = mock_pair("slow-upload");
    let ch = Box::new(ch.with_send_gate(
        SendGateMode::Request,
        gate_rx,
        Some(Arc::clone(&upload_started)),
    ));
    let timing = ConnTiming {
        heartbeat_interval: Duration::from_secs(60),
        heartbeat_timeout: Duration::from_secs(2),
        probe_timeout: Duration::from_millis(50),
        inflight_silent_check: Duration::from_millis(30),
        inflight_probe_cooldown: Duration::from_millis(500),
        ..ConnTiming::default()
    };
    let TestConn {
        mut events,
        state_rx,
        rpc_tx,
        cancel_tx,
        join,
        ..
    } = spawn_test_conn(ScriptedDialer::single(ch), lan_config(), timing);

    let epoch = connect_and_ack(&mut peer, &mut events, &state_rx, 1).await;

    // 空闲超过 inflight_silent_check（100ms > 30ms）后再发大上传，0ms 不得立刻误触发探活。
    tokio::time::advance(Duration::from_millis(100)).await;
    let reply_rx = submit_rpc(&rpc_tx, epoch, Command::ListLinks, Duration::from_secs(10)).await;
    upload_started.notified().await;
    let ClientFrame::Request { id, .. } = peer.next_frame().await else {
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
    let ClientFrame::Heartbeat { ts: probe_ts } = peer.next_frame().await else {
        panic!("大上传结束后应写出排队中的探活心跳");
    };
    peer.send(&ServerFrame::HeartbeatAck {
        ts: probe_ts,
        lan_addrs: Vec::new(),
    });
    peer.send(&empty_links_response(id));
    assert!(matches!(reply_rx.await, Ok(Ok(Reply::Links { .. }))));

    let _ = cancel_tx.send(true);
    let _ = join.await;
}

#[tokio::test]
async fn cancelled_shutdown_with_pending_aborts_writer_before_failing_pending() {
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
        tasks: Some(ConnTasks {
            reader: tokio::spawn(std::future::pending()),
            writer,
        }),
    };
    let (reply, result) = oneshot::channel();
    let pending = Pending::from([(
        1,
        PendingWaiter {
            retry: None,
            reply_tx: reply,
            submitted_at: Instant::now(),
        },
    )]);
    assert!(
        io.outgoing
            .try_send(OutboundRpc {
                payload: vec![42],
                deadline: Instant::now() + Duration::from_secs(5),
            })
            .is_ok()
    );
    let end = SessionEnd::Cancelled;
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(biased; io.shutdown(&end, pending, "h"), async {
            assert!(matches!(result.await, Ok(Err(ConnectorError::Disconnected(_)))));
            assert!(received.is_closed(), "主动断开且有在途请求时必须先中止写任务");
            assert_eq!(received.recv().await, None, "严禁在断开后幽灵写出旧请求");
        });
    })
    .await
    .expect("写任务未按时中止");
}

#[tokio::test]
async fn superseded_conn_drops_event_and_stream_resync() {
    use super::super::ConnTiming;
    use crate::conn::test_harness::{
        BOUND, ScriptedDialer, TestConn, connect_and_ack, lan_config, mock_pair, spawn_test_conn,
    };

    let (ch, mut peer) = mock_pair("stale-gen");
    let TestConn {
        mut events,
        state_rx,
        active_gens,
        rpc_tx: _rpc_tx,
        cancel_tx,
        join,
        ..
    } = spawn_test_conn(
        ScriptedDialer::single(ch),
        lan_config(),
        ConnTiming {
            heartbeat_interval: Duration::from_secs(60),
            heartbeat_timeout: Duration::from_secs(60),
            ..ConnTiming::default()
        },
    );
    connect_and_ack(&mut peer, &mut events, &state_rx, 1).await;

    // 模拟槽位已被移除或换代：后续滞留 Event 与 StreamResync 均不得推向广播通道。
    active_gens.lock().unwrap().remove("hub-r");
    peer.send(&ServerFrame::Event {
        envelope: EventEnvelope {
            seq: 2,
            ts: 2,
            session_id: Some("s1".into()),
            event: Event::BgTasksChanged,
        },
    });
    peer.send(&ServerFrame::StreamResync { latest_seq: 9 });
    peer.close_inbound();
    let _ = tokio::time::timeout(BOUND, join).await;
    drop(cancel_tx);
    while let Ok(ev) = events.try_recv() {
        assert!(
            !matches!(
                ev,
                crate::traits::HubEvent::Envelope { .. }
                    | crate::traits::HubEvent::StreamLagged { .. }
            ),
            "过期代际连接不得推送事件或重同步信号: {ev:?}"
        );
    }
}

#[tokio::test]
async fn handshake_rejects_mismatched_protocol_version() {
    use crate::conn::test_harness::mock_pair;

    let (ch, peer) = mock_pair("proto-mismatch");
    let mut io = ConnIo::start(ch);
    let (_cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
    peer.send(&ServerFrame::Welcome {
        protocol_version: PROTOCOL_VERSION.wrapping_add(1),
        server: mesh_protocol::ServerInfo {
            node_id: "hub-bad".into(),
            name: "Hub".into(),
            version: "0.1.0".into(),
            platform: "test".into(),
            data_dir: "/tmp".into(),
            log_path: String::new(),
        },
        latest_seq: 0,
        link: None,
        lan_addrs: Vec::new(),
    });
    let err = match handshake_conn_io(
        &mut io,
        Some("tok".into()),
        None,
        ConnectionVia::Lan,
        Duration::from_secs(1),
        &mut cancel_rx,
    )
    .await
    {
        Ok(_) => panic!("协议版本不一致必须拒绝握手"),
        Err(err) => err,
    };
    assert!(matches!(
        err,
        SessionEnd::Rejected(ref payload) if payload.code == ErrorCode::ProtocolMismatch
    ));
    io.shutdown(&err, Pending::new(), "hub-bad").await;
}

#[test]
fn lan_degrade_cooldown_grows_exponentially_and_caps_at_five_minutes() {
    let base = Duration::from_secs(30);
    assert_eq!(next_lan_degrade_cooldown(base, 0), Duration::from_secs(30));
    assert_eq!(next_lan_degrade_cooldown(base, 1), Duration::from_secs(60));
    assert_eq!(next_lan_degrade_cooldown(base, 2), Duration::from_secs(120));
    assert_eq!(next_lan_degrade_cooldown(base, 3), Duration::from_secs(240));
    assert_eq!(next_lan_degrade_cooldown(base, 4), Duration::from_secs(300));
    assert_eq!(next_lan_degrade_cooldown(base, 9), Duration::from_secs(300));
}
