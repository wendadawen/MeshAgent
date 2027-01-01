//! 弱网秒连、在途静默探活、抖动退避唤醒清零与稳态「中继 → 局域网」回切确定性回归测试。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mesh_protocol::{ClientFrame, Command, Reply, ServerFrame};
use mesh_transport::Dialer;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::super::ConnTiming;
use crate::conn::test_harness::{
    BOUND, DialStep, ScriptedDialer, TestConn, auto_config, connect_and_ack, empty_links_response,
    finish_hello, lan_config, mock_pair, spawn_test_conn, submit_rpc, wait_state,
};
use crate::traits::{ConnectionState, ConnectionVia, NetworkMode};

#[tokio::test]
async fn wake_half_open_races_replacement_and_switches_without_disconnect_event() {
    let dialer = Arc::new(ScriptedDialer::new());
    let (ch1, mut peer1) = mock_pair("old");
    let (ch2, mut peer2) = mock_pair("new");
    dialer.push_lan(DialStep::Ready(ch1));
    dialer.push_lan(DialStep::Ready(ch2));

    let timing = ConnTiming {
        heartbeat_interval: Duration::from_secs(60),
        heartbeat_timeout: Duration::from_secs(60),
        probe_timeout: Duration::from_secs(10),
        probe_race_delay: Duration::from_millis(40),
        ..ConnTiming::default()
    };
    let TestConn {
        mut events,
        state_rx,
        rpc_tx,
        cancel_tx,
        wake_tx,
        join,
        ..
    } = spawn_test_conn(dialer, lan_config(), timing);

    let epoch = connect_and_ack(&mut peer1, &mut events, &state_rx, 1).await;
    let initial_gen = match &state_rx.borrow().0 {
        ConnectionState::Connected { conn_gen, .. } => *conn_gen,
        other => panic!("预期初始 Connected，实际: {other:?}"),
    };
    assert_eq!(initial_gen, 1);

    // 模拟切前台唤醒，但旧连接半开无任何响应：40ms 后并行替代连接应接管，远早于 10s probe_timeout。
    wake_tx.send_modify(crate::conn::WakeSignal::bump_soft);
    assert!(matches!(
        peer1.next_frame().await,
        ClientFrame::Heartbeat { .. }
    ));
    finish_hello(&mut peer2, 2).await;

    // 验证无缝切换过程中从未经过 Reconnecting / Disconnected，且 conn_gen 严格递增。
    let next_connected = wait_state(&mut events, |s| {
        assert!(
            !matches!(
                s,
                ConnectionState::Reconnecting { .. } | ConnectionState::Disconnected { .. }
            ),
            "竞速替换不应产生闪断状态: {s:?}"
        );
        matches!(s, ConnectionState::Connected { latest_seq: 2, .. })
    })
    .await;
    assert!(matches!(
        next_connected,
        ConnectionState::Connected { conn_gen, .. } if conn_gen > initial_gen
    ));

    // 切换后沿用原 session_epoch 的待发 RPC 必须在新连接上正常送达并获回复。
    let reply_rx = submit_rpc(&rpc_tx, epoch, Command::ListLinks, Duration::from_secs(5)).await;
    let ClientFrame::Request { id, .. } = peer2.next_frame().await else {
        panic!("预期 RPC 路由至新连接");
    };
    peer2.send(&empty_links_response(id));
    assert!(matches!(
        timeout(BOUND, reply_rx).await.expect("等待响应"),
        Ok(Ok(Reply::Links { .. }))
    ));

    let _ = cancel_tx.send(true);
    let _ = timeout(BOUND, join).await;
}

#[tokio::test]
async fn wake_probe_reply_cancels_inflight_replacement_dial() {
    let dialer = Arc::new(ScriptedDialer::new());
    let (ch1, mut peer1) = mock_pair("live");
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let drop_notify = Arc::new(Notify::new());
    dialer.push_lan(DialStep::Ready(ch1));
    dialer.push_lan(DialStep::WaitDrop(
        Arc::clone(&started),
        Arc::clone(&dropped),
        Arc::clone(&drop_notify),
    ));

    let timing = ConnTiming {
        heartbeat_interval: Duration::from_secs(60),
        heartbeat_timeout: Duration::from_secs(60),
        probe_timeout: Duration::from_secs(10),
        probe_race_delay: Duration::from_millis(30),
        ..ConnTiming::default()
    };
    let TestConn {
        mut events,
        state_rx,
        rpc_tx: _rpc_tx,
        cancel_tx,
        wake_tx,
        join,
        ..
    } = spawn_test_conn(dialer, lan_config(), timing);
    connect_and_ack(&mut peer1, &mut events, &state_rx, 1).await;

    wake_tx.send_modify(crate::conn::WakeSignal::bump_soft);
    let ClientFrame::Heartbeat { ts: probe_ts } = peer1.next_frame().await else {
        panic!("预期唤醒探活心跳");
    };
    // 等待替代建连任务真正启动，随后老连接先回 Pong，替代任务必须立即被取消。
    timeout(BOUND, started.notified())
        .await
        .expect("替代建连应启动");
    peer1.send(&ServerFrame::HeartbeatAck {
        ts: probe_ts,
        lan_addrs: Vec::new(),
    });
    if !dropped.load(Ordering::Acquire) {
        timeout(BOUND, drop_notify.notified())
            .await
            .expect("老连接回包后替代建连必须被取消");
    }

    let _ = cancel_tx.send(true);
    let _ = timeout(BOUND, join).await;
}

#[tokio::test(start_paused = true)]
async fn inflight_silent_rpc_triggers_throttled_active_probe() {
    let dialer = Arc::new(ScriptedDialer::new());
    let (ch1, mut peer1) = mock_pair("lan");
    dialer.push_lan(DialStep::Ready(ch1));

    let timing = ConnTiming {
        heartbeat_interval: Duration::from_secs(60),
        heartbeat_timeout: Duration::from_secs(60),
        probe_timeout: Duration::from_secs(5),
        inflight_silent_check: Duration::from_millis(50),
        inflight_probe_cooldown: Duration::from_millis(120),
        ..ConnTiming::default()
    };
    let TestConn {
        mut events,
        state_rx,
        rpc_tx,
        cancel_tx,
        join,
        ..
    } = spawn_test_conn(dialer, lan_config(), timing);

    let epoch = connect_and_ack(&mut peer1, &mut events, &state_rx, 1).await;
    let reply_rx = submit_rpc(&rpc_tx, epoch, Command::ListLinks, Duration::from_secs(5)).await;
    let ClientFrame::Request { id, .. } = peer1.next_frame().await else {
        panic!("预期 RPC 请求帧");
    };

    // 静默达到 50ms 阈值后自动触发第 1 次探活，且不会等待 60s 心跳周期。
    let ClientFrame::Heartbeat { ts: p1 } = peer1.next_frame().await else {
        panic!("在途请求静默应触发主动探活");
    };
    let first_probe_at = tokio::time::Instant::now();
    peer1.send(&ServerFrame::HeartbeatAck {
        ts: p1,
        lan_addrs: Vec::new(),
    });

    // 第 2 次探活必须受 120ms cooldown 节流保护，不形成风暴。
    let ClientFrame::Heartbeat { ts: p2 } = peer1.next_frame().await else {
        panic!("持续静默冷却到期后应再次探活");
    };
    assert!(
        first_probe_at.elapsed() >= timing.inflight_probe_cooldown,
        "探活必须受最小间隔节流，实际间隔: {:?}",
        first_probe_at.elapsed()
    );
    peer1.send(&ServerFrame::HeartbeatAck {
        ts: p2,
        lan_addrs: Vec::new(),
    });
    peer1.send(&empty_links_response(id));
    assert!(matches!(
        timeout(BOUND, reply_rx).await.expect("等待响应"),
        Ok(Ok(Reply::Links { .. }))
    ));

    let _ = cancel_tx.send(true);
    let _ = timeout(BOUND, join).await;
}

#[tokio::test]
async fn wake_during_backoff_resets_backoff_and_reconnects_immediately() {
    let dialer = Arc::new(ScriptedDialer::new());
    let (ch1, mut peer1) = mock_pair("c1");
    let (ch2, mut peer2) = mock_pair("c2");
    dialer.push_lan(DialStep::Err("暂不可达"));
    dialer.push_lan(DialStep::Ready(ch1));
    dialer.push_lan(DialStep::Ready(ch2));

    let timing = ConnTiming {
        heartbeat_interval: Duration::from_secs(60),
        heartbeat_timeout: Duration::from_secs(60),
        backoff_initial: Duration::from_secs(30),
        backoff_max: Duration::from_secs(30),
        ..ConnTiming::default()
    };
    let TestConn {
        mut events,
        rpc_tx: _rpc_tx,
        cancel_tx,
        wake_tx,
        join,
        ..
    } = spawn_test_conn(dialer, lan_config(), timing);

    wait_state(&mut events, |s| {
        matches!(s, ConnectionState::Reconnecting { attempt: 1 })
    })
    .await;
    // 即使退避长达 30s，唤醒后也必须立刻重拨建连。
    wake_tx.send_modify(crate::conn::WakeSignal::bump_soft);
    finish_hello(&mut peer1, 1).await;
    wait_state(&mut events, |s| {
        matches!(s, ConnectionState::Connected { .. })
    })
    .await;
    let _ = peer1.next_frame().await;
    peer1.close_inbound();
    wait_state(&mut events, |s| {
        matches!(s, ConnectionState::Reconnecting { attempt: 2 })
    })
    .await;
    // 再次唤醒确认退避依然可以被立即跳过并成功重连。
    wake_tx.send_modify(crate::conn::WakeSignal::bump_soft);
    finish_hello(&mut peer2, 2).await;
    wait_state(&mut events, |s| {
        matches!(s, ConnectionState::Connected { latest_seq: 2, .. })
    })
    .await;

    let _ = cancel_tx.send(true);
    let _ = timeout(BOUND, join).await;
}

#[tokio::test]
async fn relay_steady_auto_switches_back_to_lan_and_drains_inflight_rpc() {
    let dialer = Arc::new(ScriptedDialer::new());
    let (relay_ch, mut relay_peer) = mock_pair("relay");
    let (lan_ch, mut lan_peer) = mock_pair("lan");
    // 首次拨号 LAN 失败回退至 Relay；随后后台探优 LAN 恢复并成功握手。
    dialer.push_lan(DialStep::Err("不在局域网"));
    dialer.push_relay(DialStep::Ready(relay_ch));
    dialer.push_lan(DialStep::Ready(lan_ch));

    let timing = ConnTiming {
        heartbeat_interval: Duration::from_secs(60),
        heartbeat_timeout: Duration::from_secs(60),
        switchback_interval: Duration::from_millis(60),
        switchback_cooldown: Duration::from_secs(300),
        switchback_probe_timeout: Duration::from_secs(2),
        ..ConnTiming::default()
    };
    let TestConn {
        mut events,
        state_rx,
        rpc_tx,
        cancel_tx,
        join,
        ..
    } = spawn_test_conn(
        Arc::clone(&dialer) as Arc<dyn Dialer>,
        auto_config(NetworkMode::Auto),
        timing,
    );

    let epoch = connect_and_ack(&mut relay_peer, &mut events, &state_rx, 1).await;
    let relay_gen = match &state_rx.borrow().0 {
        ConnectionState::Connected {
            via: ConnectionVia::Relay,
            conn_gen,
            ..
        } => *conn_gen,
        other => panic!("预期初始中继 Connected，实际: {other:?}"),
    };
    assert_eq!(relay_gen, 1);

    // 切换前在 Relay 上发出一条在途 RPC，暂不回复，待 LAN 回切完成后再回包验证无丢弃。
    let reply_rx = submit_rpc(&rpc_tx, epoch, Command::ListLinks, Duration::from_secs(5)).await;
    let ClientFrame::Request {
        id: relay_req_id, ..
    } = relay_peer.next_frame().await
    else {
        panic!("预期请求走中继");
    };

    // 后台 LAN 探优完成握手后无缝回切至 Lan，且不产生任何 Reconnecting/Disconnected，conn_gen 严格递增。
    finish_hello(&mut lan_peer, 2).await;
    let lan_connected = wait_state(&mut events, |s| {
        assert!(
            !matches!(
                s,
                ConnectionState::Reconnecting { .. } | ConnectionState::Disconnected { .. }
            ),
            "中继回切不应闪断: {s:?}"
        );
        matches!(
            s,
            ConnectionState::Connected {
                via: ConnectionVia::Lan,
                ..
            }
        )
    })
    .await;
    assert!(matches!(
        lan_connected,
        ConnectionState::Connected { conn_gen, .. } if conn_gen > relay_gen
    ));

    // 中继上的在途 RPC 依然正常收到回复，随后中继通道被优雅关闭。
    relay_peer.send(&empty_links_response(relay_req_id));
    assert!(matches!(
        timeout(BOUND, reply_rx).await.expect("等待中继排空响应"),
        Ok(Ok(Reply::Links { .. }))
    ));
    relay_peer.wait_closed().await;

    let _ = cancel_tx.send(true);
    let _ = timeout(BOUND, join).await;
}

#[tokio::test]
async fn relay_only_mode_never_probes_lan_for_switchback() {
    let dialer = Arc::new(ScriptedDialer::new());
    let (relay_ch, mut relay_peer) = mock_pair("relay");
    dialer.push_relay(DialStep::Ready(relay_ch));
    let lan_dials = Arc::clone(&dialer.lan_dials);

    let timing = ConnTiming {
        heartbeat_interval: Duration::from_millis(60),
        heartbeat_timeout: Duration::from_secs(5),
        switchback_interval: Duration::from_millis(20),
        ..ConnTiming::default()
    };
    let TestConn {
        mut events,
        rpc_tx: _rpc_tx,
        cancel_tx,
        join,
        ..
    } = spawn_test_conn(dialer, auto_config(NetworkMode::RelayOnly), timing);

    finish_hello(&mut relay_peer, 1).await;
    wait_state(&mut events, |s| {
        matches!(
            s,
            ConnectionState::Connected {
                via: ConnectionVia::Relay,
                ..
            }
        )
    })
    .await;
    // 用两轮稳态心跳事件驱动等待，确认期间从未触发任何 LAN 探测且心跳刷新不递增 conn_gen。
    for _ in 0..2 {
        let ClientFrame::Heartbeat { ts } = relay_peer.next_frame().await else {
            panic!("预期中继心跳");
        };
        relay_peer.send(&ServerFrame::HeartbeatAck {
            ts,
            lan_addrs: Vec::new(),
        });
        let ack_state = wait_state(&mut events, |s| {
            matches!(
                s,
                ConnectionState::Connected {
                    latency_ms: Some(_),
                    ..
                }
            )
        })
        .await;
        assert!(matches!(
            ack_state,
            ConnectionState::Connected { conn_gen: 1, .. }
        ));
    }
    assert_eq!(lan_dials.load(Ordering::Relaxed), 0);

    let _ = cancel_tx.send(true);
    let _ = timeout(BOUND, join).await;
}

#[tokio::test]
async fn replacement_cutover_drains_inflight_rpc_cleanly() {
    let dialer = Arc::new(ScriptedDialer::new());
    let (ch1, mut peer1) = mock_pair("old");
    let (ch2, mut peer2) = mock_pair("new");
    dialer.push_lan(DialStep::Ready(ch1));
    dialer.push_lan(DialStep::Ready(ch2));

    let timing = ConnTiming {
        heartbeat_interval: Duration::from_secs(60),
        heartbeat_timeout: Duration::from_secs(60),
        probe_timeout: Duration::from_secs(5),
        probe_race_delay: Duration::from_millis(30),
        ..ConnTiming::default()
    };
    let TestConn {
        mut events,
        state_rx,
        rpc_tx,
        cancel_tx,
        wake_tx,
        join,
        ..
    } = spawn_test_conn(dialer, lan_config(), timing);

    let epoch = connect_and_ack(&mut peer1, &mut events, &state_rx, 1).await;

    let rpc_reply_rx = submit_rpc(&rpc_tx, epoch, Command::ListLinks, Duration::from_secs(5)).await;
    let ClientFrame::Request { id: slow_id, .. } = peer1.next_frame().await else {
        panic!("预期在途请求");
    };

    // 唤醒后旧连接不回心跳，新连接 30ms 后完成握手接管（ReplacementDone）。
    wake_tx.send_modify(crate::conn::WakeSignal::bump_soft);
    assert!(matches!(
        peer1.next_frame().await,
        ClientFrame::Heartbeat { .. }
    ));
    finish_hello(&mut peer2, 2).await;
    wait_state(&mut events, |s| {
        assert!(!matches!(
            s,
            ConnectionState::Reconnecting { .. } | ConnectionState::Disconnected { .. }
        ));
        matches!(s, ConnectionState::Connected { latest_seq: 2, .. })
    })
    .await;

    // 排空期旧连接上的在途 RPC 响应必须安全送达。
    peer1.send(&empty_links_response(slow_id));
    assert!(matches!(
        timeout(BOUND, rpc_reply_rx)
            .await
            .expect("等待旧连接排空响应"),
        Ok(Ok(Reply::Links { .. }))
    ));

    let _ = cancel_tx.send(true);
    let _ = timeout(BOUND, join).await;
}

#[tokio::test(start_paused = true)]
async fn heartbeat_ack_with_fresh_lan_addrs_triggers_immediate_relay_to_lan_switchback() {
    let dialer = Arc::new(ScriptedDialer::new());
    let (relay_ch, mut relay_peer) = mock_pair("relay");
    let (lan_ch, mut lan_peer) = mock_pair("lan-new");
    dialer.push_lan(DialStep::Err("旧 IP 不可达"));
    dialer.push_relay(DialStep::Ready(relay_ch));
    dialer.push_lan(DialStep::Ready(lan_ch));

    let timing = ConnTiming {
        heartbeat_interval: Duration::from_secs(20),
        heartbeat_timeout: Duration::from_secs(15),
        switchback_interval: Duration::from_secs(600),
        switchback_probe_timeout: Duration::from_secs(2),
        ..ConnTiming::default()
    };
    let mut cfg = auto_config(NetworkMode::Auto);
    cfg.lan_urls = vec!["ws://192.168.0.101:39771/ws".into()];
    let TestConn {
        mut events,
        state_rx,
        rpc_tx: _rpc_tx,
        cancel_tx,
        join,
        ..
    } = spawn_test_conn(Arc::clone(&dialer) as Arc<dyn Dialer>, cfg, timing);

    connect_and_ack(&mut relay_peer, &mut events, &state_rx, 1).await;
    assert!(matches!(
        state_rx.borrow().0,
        ConnectionState::Connected {
            via: ConnectionVia::Relay,
            ..
        }
    ));

    // 推进到下一轮常规心跳：Hub 在 HeartbeatAck 附带新局域网地址，即便常规探优周期长达 600s 也必须立刻触发回切。
    tokio::time::advance(Duration::from_secs(20)).await;
    let ClientFrame::Heartbeat { ts } = relay_peer.next_frame().await else {
        panic!("预期常规中继心跳");
    };
    relay_peer.send(&ServerFrame::HeartbeatAck {
        ts,
        lan_addrs: vec!["192.168.145.43:39771".to_owned()],
    });
    tokio::time::advance(Duration::from_millis(200)).await;
    finish_hello(&mut lan_peer, 2).await;
    wait_state(&mut events, |s| {
        matches!(
            s,
            ConnectionState::Connected {
                via: ConnectionVia::Lan,
                latest_seq: 2,
                ..
            }
        )
    })
    .await;

    let _ = cancel_tx.send(true);
    let _ = timeout(BOUND, join).await;
}
