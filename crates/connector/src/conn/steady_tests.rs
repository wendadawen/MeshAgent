//! 心跳进展顺延、真实上线 RTT 窗口、在途静默复用、休眠滞留帧隔离与排空回收回归测试。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use mesh_protocol::{ClientFrame, Command, Reply, ServerFrame};
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout};

use crate::conn::test_harness::{
    ScriptedDialer, SendGateMode, TestConn, connect_and_ack, empty_links_response, lan_config,
    mock_pair, spawn_test_conn, submit_rpc,
};
use crate::traits::ConnectionState;

use super::super::beat::{
    Beat, BeatKind, PendingBeat, WritePhase, advance_beat_on_timeout, disarm_probe_race,
    send_heartbeat,
};
use super::super::io::{ConnIo, HeartbeatSlot, OutboundRpc, Pending};
use super::super::{ConnTiming, SessionEnd};

fn pending_beat(deadline: Instant, token_ts: i64, sent_at: Instant, is_probe: bool) -> Beat {
    Beat::Pending(PendingBeat {
        deadline,
        token_ts,
        hb_seq: 1,
        sent_at,
        progress_mark: sent_at,
        read_progress_mark: sent_at,
        phase: WritePhase::Queued,
        kind: if is_probe {
            BeatKind::InFlight
        } else {
            BeatKind::Regular
        },
        deadline_cap: None,
    })
}

#[tokio::test(start_paused = true)]
async fn continuous_chunk_progress_keeps_wait_ack_alive_beyond_multiple_intervals_and_uses_wire_rtt()
 {
    let base = Instant::now();
    let progress_us = Arc::new(AtomicU64::new(0));
    let (gate_tx, gate_rx) = oneshot::channel();
    let (ch, _peer) = mock_pair("progress-test");
    let ch = Box::new(
        ch.with_progress(base, Arc::clone(&progress_us))
            .with_send_gate(SendGateMode::Request, gate_rx, None),
    );
    let io = ConnIo::start(ch);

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
    let now = Instant::now();
    let mut beat = pending_beat(now + hb_timeout, 100, now, false);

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
        kind: BeatKind::Regular,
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
        Beat::Pending(p) if matches!(p.kind, BeatKind::Regular) => {
            assert_eq!(p.phase, WritePhase::Sent);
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
    let (_gate_tx, gate_rx) = oneshot::channel();
    let (ch, _peer) = mock_pair("progress-test");
    let ch = Box::new(ch.with_send_gate(SendGateMode::Request, gate_rx, None));
    let io = ConnIo::start(ch);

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
    let mut beat = pending_beat(start + probe_limit, 200, start, true);

    // 第 4s 触发唯一一次按 probe_limit(4s) 顺延至第 8s（绝不是 4s + 15s = 19s）。
    tokio::time::advance(probe_limit).await;
    assert!(
        advance_beat_on_timeout(&mut beat, &io, Instant::now(), hb_timeout, probe_limit).is_ok()
    );
    let Beat::Pending(PendingBeat {
        deadline,
        kind: BeatKind::InFlight,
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
        read_progress_mark: probe_started,
        phase: WritePhase::Queued,
        kind: BeatKind::Wake {
            race_at: Some(probe_started + Duration::from_millis(250)),
            fresh_after: probe_started,
        },
        deadline_cap: None,
    });
    let mut replacement = None;

    // 唤醒当轮（allow_disarm = false）或休眠前滞留帧（received_at <= probe_started）均不得撤防。
    disarm_probe_race(&mut beat, &mut replacement, probe_started, false);
    assert!(matches!(
        beat,
        Beat::Pending(PendingBeat {
            kind: BeatKind::Wake {
                race_at: Some(_),
                ..
            },
            ..
        })
    ));
    disarm_probe_race(&mut beat, &mut replacement, before_sleep, true);
    assert!(matches!(
        beat,
        Beat::Pending(PendingBeat {
            kind: BeatKind::Wake {
                race_at: Some(_),
                ..
            },
            ..
        })
    ));

    // 休眠后新到达的确认帧允许撤防。
    tokio::time::advance(Duration::from_millis(10)).await;
    disarm_probe_race(&mut beat, &mut replacement, Instant::now(), true);
    assert!(matches!(
        beat,
        Beat::Pending(PendingBeat {
            kind: BeatKind::Wake { race_at: None, .. },
            ..
        })
    ));
}

#[tokio::test(start_paused = true)]
async fn inflight_silent_check_reuses_wait_ack_token_without_dropping_ack() {
    let (ch, mut peer) = mock_pair("progress-test");
    let timing = ConnTiming {
        heartbeat_interval: Duration::from_millis(100),
        heartbeat_timeout: Duration::from_secs(5),
        probe_timeout: Duration::from_millis(300),
        inflight_silent_check: Duration::from_millis(60),
        inflight_probe_cooldown: Duration::from_secs(5),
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

    // 提交 RPC，先让 100ms 常规心跳发出进入 WaitAck，再过 60ms 触发 inflight_silent_check。
    tokio::time::advance(Duration::from_millis(80)).await;
    let reply_rx = submit_rpc(&rpc_tx, epoch, Command::ListLinks, Duration::from_secs(5)).await;
    let ClientFrame::Request { id, .. } = peer.next_frame().await else {
        panic!("预期 RPC 请求");
    };
    // 推进 25ms 触发常规心跳（进入 WaitAck），暂不回 Ack。
    tokio::time::advance(Duration::from_millis(25)).await;
    let ClientFrame::Heartbeat { ts: wait_ts } = peer.next_frame().await else {
        panic!("预期常规心跳");
    };
    // 再推进 70ms 触发 inflight_silent_check：必须复用 wait_ts，不再发第二条心跳。
    tokio::time::advance(Duration::from_millis(70)).await;
    assert!(
        peer.try_next_raw().is_err(),
        "复用在途 WaitAck 时不得重发新心跳覆写令牌"
    );

    // 此时旧 WaitAck 的回执到达必须被接受并保持连接健康，超过 probe_timeout(300ms) 不得断连。
    peer.send(&ServerFrame::HeartbeatAck {
        ts: wait_ts,
        lan_addrs: Vec::new(),
    });
    tokio::time::advance(Duration::from_millis(50)).await;
    peer.send(&empty_links_response(id));
    assert!(matches!(reply_rx.await, Ok(Ok(Reply::Links { .. }))));
    assert!(matches!(
        state_rx.borrow().0,
        ConnectionState::Connected { .. }
    ));

    let _ = cancel_tx.send(true);
    let _ = join.await;
}

#[tokio::test(start_paused = true)]
async fn stuck_heartbeat_send_itself_times_out_at_deadline_without_doubling() {
    let (_gate_tx, gate_rx) = oneshot::channel();
    let (ch, mut peer) = mock_pair("hb-block");
    let ch = Box::new(ch.with_send_gate(SendGateMode::Heartbeat, gate_rx, None));
    let io = ConnIo::start(ch);
    send_heartbeat(&io.heartbeat, 300, 1).expect("心跳入队");
    assert!(matches!(
        peer.next_frame().await,
        ClientFrame::Heartbeat { .. }
    ));
    tokio::task::yield_now().await;
    assert!(io.is_writing_hb(1), "心跳本身应处于底层发送中");

    let hb_timeout = Duration::from_secs(15);
    let probe_limit = Duration::from_secs(4);
    let start = Instant::now();
    let mut beat = pending_beat(start + probe_limit, 300, start, true);
    tokio::time::advance(probe_limit).await;
    assert!(
        advance_beat_on_timeout(&mut beat, &io, Instant::now(), hb_timeout, probe_limit).is_err(),
        "心跳本身卡在发送时必须在 deadline 准时判死，不得顺延翻倍"
    );
    io.shutdown(&SessionEnd::Cancelled, Pending::new(), "h-hb")
        .await;
}

#[tokio::test]
async fn send_rpc_full_rolls_back_pending_without_killing_healthy_conn() {
    use super::super::io::MAX_PENDING_RPCS;
    use crate::traits::ConnectorError;
    use tokio::sync::Notify;

    let upload_started = Arc::new(Notify::new());
    let (gate_tx, gate_rx) = oneshot::channel();
    let (ch, mut peer) = mock_pair("full-queue");
    let ch = Box::new(ch.with_send_gate(
        SendGateMode::Request,
        gate_rx,
        Some(Arc::clone(&upload_started)),
    ));
    let timing = ConnTiming {
        heartbeat_interval: Duration::from_secs(60),
        heartbeat_timeout: Duration::from_secs(60),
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

    // 第 1 条请求占住 writer，再填满 pending(256) 与 outgoing(255/256)，并用第 257 条作确定性同步栅栏。
    let first_rx = submit_rpc(&rpc_tx, epoch, Command::ListLinks, Duration::from_secs(30)).await;
    upload_started.notified().await;
    let ClientFrame::Request { id: first_id, .. } = peer.next_frame().await else {
        panic!("预期首条请求");
    };
    let mut waiters = Vec::with_capacity(MAX_PENDING_RPCS);
    for _ in 0..(MAX_PENDING_RPCS - 1) {
        waiters.push(submit_rpc(&rpc_tx, epoch, Command::ListLinks, Duration::from_secs(30)).await);
    }
    let cap_probe = submit_rpc(&rpc_tx, epoch, Command::ListLinks, Duration::from_secs(30)).await;
    assert!(matches!(
        timeout(Duration::from_secs(2), cap_probe).await,
        Ok(Ok(Err(ConnectorError::Timeout(_))))
    ));
    // 放弃两条等待者使 pending 留出空位，再补入 1 条正好塞满 outgoing(256/256) 且 pending=255<256。
    let _ = waiters.pop();
    let _ = waiters.pop();
    waiters.push(submit_rpc(&rpc_tx, epoch, Command::ListLinks, Duration::from_secs(30)).await);

    // 此时 outgoing 已满，新提交 RPC 必须仅返回单次 Timeout、回滚 pending，且连接保持 Connected。
    let overflow_rx = submit_rpc(&rpc_tx, epoch, Command::ListLinks, Duration::from_secs(30)).await;
    let err = timeout(Duration::from_secs(2), overflow_rx)
        .await
        .expect("满队列应立刻返回")
        .expect("回执通道")
        .expect_err("满队列应返回单次超时错误");
    assert!(matches!(err, ConnectorError::Timeout(_)));
    assert!(matches!(
        state_rx.borrow().0,
        ConnectionState::Connected { .. }
    ));

    // 放行 writer 后首条请求依然正常完成，证明健康连接未被销毁。
    let _ = gate_tx.send(());
    peer.send(&empty_links_response(first_id));
    assert!(matches!(
        timeout(Duration::from_secs(2), first_rx).await,
        Ok(Ok(Ok(Reply::Links { .. })))
    ));

    let _ = cancel_tx.send(true);
    let _ = join.await;
}

#[tokio::test(start_paused = true)]
async fn stalled_hb_seq_bypass_wake_cap_and_writer_send_fail_are_bounded() {
    use super::super::beat::{BeatSpec, ProbeState};
    use async_trait::async_trait;
    use mesh_transport::{Channel, TransportError};

    // BUG-398: 更早心跳卡在发送时，休眠重发新 seq=2 仍须命中 is_writing_hb 准时判死。
    let (_g1, g1_rx) = oneshot::channel();
    let (ch, mut peer) = mock_pair("hb-seq-bypass");
    let io = ConnIo::start(Box::new(ch.with_send_gate(
        SendGateMode::Heartbeat,
        g1_rx,
        None,
    )));
    send_heartbeat(&io.heartbeat, 300, 1).expect("旧心跳");
    assert!(matches!(
        peer.next_frame().await,
        ClientFrame::Heartbeat { .. }
    ));
    tokio::task::yield_now().await;
    send_heartbeat(&io.heartbeat, 301, 2).expect("新心跳");
    assert!(io.is_writing_hb(2));
    let (t0, hb_t, probe_t) = (
        Instant::now(),
        Duration::from_secs(15),
        Duration::from_secs(4),
    );
    let mut b = Beat::Pending(PendingBeat {
        deadline: t0 + probe_t,
        token_ts: 301,
        hb_seq: 2,
        sent_at: t0,
        progress_mark: t0,
        read_progress_mark: t0,
        phase: WritePhase::Queued,
        kind: BeatKind::Wake {
            race_at: Some(t0 + Duration::from_millis(250)),
            fresh_after: t0,
        },
        deadline_cap: None,
    });
    tokio::time::advance(probe_t).await;
    assert!(advance_beat_on_timeout(&mut b, &io, Instant::now(), hb_t, probe_t).is_err());
    io.shutdown(&SessionEnd::Cancelled, Pending::new(), "h-hb2")
        .await;

    // BUG-670 + BUG-673: wake_active 必须设 fresh_after，且不得击穿原常规心跳 deadline_cap。
    let (ch2, mut peer2) = mock_pair("wake-cap");
    let io2 = ConnIo::start(ch2);
    let s = Instant::now();
    let mut probe = ProbeState::new(s);
    probe
        .send_beat(
            &io2,
            BeatSpec {
                sent_at: s,
                deadline: s + hb_t,
                kind: BeatKind::Regular,
            },
        )
        .expect("常规心跳");
    assert!(matches!(
        peer2.next_frame().await,
        ClientFrame::Heartbeat { .. }
    ));
    tokio::time::advance(Duration::from_secs(13)).await;
    let wake_at = Instant::now();
    probe
        .enter_wake_probe(&io2, wake_at, probe_t, Duration::from_millis(250), false)
        .expect("唤醒探活");
    assert!(matches!(
        peer2.next_frame().await,
        ClientFrame::Heartbeat { .. }
    ));
    tokio::task::yield_now().await;
    assert!(matches!(
        probe.beat,
        Beat::Pending(p) if p.kind.fresh_after()== Some(wake_at) && p.deadline_cap == Some(s + hb_t)
    ));
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(advance_beat_on_timeout(&mut probe.beat, &io2, Instant::now(), hb_t, probe_t).is_err());
    io2.shutdown(&SessionEnd::Cancelled, Pending::new(), "h-cap")
        .await;

    // BUG-669: writer send() 报错必须立即通过 incoming 上报 SessionEnd::Lost。
    struct FailWrite;
    #[async_trait]
    impl Channel for FailWrite {
        async fn send(&self, _: Vec<u8>) -> Result<(), TransportError> {
            Err(TransportError::Connect("broken".into()))
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
            std::future::pending().await
        }
        async fn close(&self) -> Result<(), TransportError> {
            Ok(())
        }
        fn peer_label(&self) -> String {
            "fail-write".into()
        }
    }
    let mut io3 = ConnIo::start(Box::new(FailWrite));
    send_heartbeat(&io3.heartbeat, 1, 1).expect("入队心跳");
    let got = timeout(Duration::from_secs(1), io3.incoming.recv())
        .await
        .expect("即时唤醒")
        .expect("结果");
    assert!(matches!(got, Err(SessionEnd::Lost(_))));
    io3.shutdown(&SessionEnd::Cancelled, Pending::new(), "h-wf")
        .await;
}

#[tokio::test(start_paused = true)]
async fn inbound_read_progress_keeps_wired_probe_alive_during_large_download_and_respects_fresh_after()
 {
    let base = Instant::now();
    let read_us = Arc::new(AtomicU64::new(0));
    let (ch, mut peer) = mock_pair("large-download");
    let io = ConnIo::start(Box::new(ch.with_read_progress(base, Arc::clone(&read_us))));

    send_heartbeat(&io.heartbeat, 500, 1).expect("心跳入队");
    assert!(matches!(
        peer.next_frame().await,
        ClientFrame::Heartbeat { ts: 500 }
    ));
    tokio::task::yield_now().await;
    assert!(io.hb_sent_at(1).is_some(), "心跳应已写出");

    let hb_t = Duration::from_secs(25);
    let probe_t = Duration::from_secs(10);
    let start = Instant::now();
    let mut beat = pending_beat(start + probe_t, 500, start, true);

    // 模拟服务端连续 24s 分片下发大响应（阻塞 HeartbeatAck）：持续读进展必须保活，不得误判心跳超时。
    for step in 1..=3 {
        tokio::time::advance(Duration::from_secs(8)).await;
        let us = u64::try_from(base.elapsed().as_micros()).unwrap_or(u64::MAX);
        read_us.store(us, Ordering::Release);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(
            advance_beat_on_timeout(&mut beat, &io, Instant::now(), hb_t, probe_t).is_ok(),
            "第 {step} 轮持续入站分片读进展不应误杀连接"
        );
    }

    // 读进展停滞满 probe_t(10s) 后立即判死。
    tokio::time::advance(probe_t).await;
    assert!(
        advance_beat_on_timeout(&mut beat, &io, Instant::now(), hb_t, probe_t).is_err(),
        "入站分片停滞超时必须立即判死"
    );

    // 休眠/切网唤醒后的滞留读进展（<= fresh_after）绝不得给半开死链续命。
    let stale_read = Instant::now();
    read_us.store(
        u64::try_from(base.elapsed().as_micros()).unwrap_or(u64::MAX),
        Ordering::Release,
    );
    tokio::time::advance(Duration::from_millis(50)).await;
    let wake_at = Instant::now();
    let mut wake_beat = Beat::Pending(PendingBeat {
        deadline: wake_at + probe_t,
        token_ts: 500,
        hb_seq: 1,
        sent_at: wake_at,
        progress_mark: wake_at,
        read_progress_mark: stale_read - Duration::from_millis(10),
        phase: WritePhase::Sent,
        kind: BeatKind::Wake {
            race_at: None,
            fresh_after: wake_at,
        },
        deadline_cap: Some(wake_at + probe_t),
    });
    tokio::time::advance(probe_t).await;
    assert!(
        advance_beat_on_timeout(&mut wake_beat, &io, Instant::now(), hb_t, probe_t).is_err(),
        "早于 fresh_after 的旧读进展绝不得给半开死链续命"
    );
    io.shutdown(&SessionEnd::Cancelled, Pending::new(), "h-dl")
        .await;
}
