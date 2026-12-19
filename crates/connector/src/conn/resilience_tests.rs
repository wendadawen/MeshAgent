//! 弱网秒连、在途静默探活、抖动退避唤醒清零与稳态「中继 → 局域网」回切确定性回归测试。

#[path = "resilience_harness_tests.rs"]
mod harness;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mesh_protocol::{ClientFrame, Command, Reply, RpcResult, ServerFrame};
use mesh_transport::Dialer;
use tokio::sync::{Notify, oneshot};
use tokio::time::timeout;

use self::harness::{
    BOUND, DialStep, ScriptedDialer, TestConn, auto_config, finish_hello, lan_config, mock_pair,
    spawn_test_conn, wait_state,
};
use super::super::{ConnTiming, PendingRpc};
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

    finish_hello(&mut peer1, 1).await;
    wait_state(&mut events, |s| {
        matches!(s, ConnectionState::Connected { .. })
    })
    .await;
    // 消耗首次自动心跳并回包进入 Idle。
    let ClientFrame::Heartbeat { ts } = peer1.next_frame().await else {
        panic!("预期首次心跳");
    };
    peer1.send(&ServerFrame::HeartbeatAck { ts });
    let epoch = state_rx.borrow().1;

    // 模拟切前台唤醒，但旧连接半开无任何响应：40ms 后并行替代连接应接管，远早于 10s probe_timeout。
    wake_tx.send_modify(|s| *s = s.wrapping_add(1));
    assert!(matches!(
        peer1.next_frame().await,
        ClientFrame::Heartbeat { .. }
    ));
    finish_hello(&mut peer2, 2).await;

    // 验证无缝切换过程中从未经过 Reconnecting / Disconnected。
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
    assert!(matches!(next_connected, ConnectionState::Connected { .. }));

    // 切换后沿用原 session_epoch 的待发 RPC 必须在新连接上正常送达并获回复。
    let (reply_tx, reply_rx) = oneshot::channel();
    rpc_tx
        .send(PendingRpc {
            session_epoch: epoch,
            command: Command::ListLinks,
            deadline: tokio::time::Instant::now() + Duration::from_secs(5),
            reply_tx,
        })
        .await
        .expect("提交 RPC");
    let ClientFrame::Request { id, .. } = peer2.next_frame().await else {
        panic!("预期 RPC 路由至新连接");
    };
    peer2.send(&ServerFrame::Response {
        id,
        result: RpcResult::Ok(Box::new(Reply::Links { links: vec![] })),
    });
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
        rpc_tx: _rpc_tx,
        cancel_tx,
        wake_tx,
        join,
        ..
    } = spawn_test_conn(dialer, lan_config(), timing);
    finish_hello(&mut peer1, 1).await;
    wait_state(&mut events, |s| {
        matches!(s, ConnectionState::Connected { .. })
    })
    .await;
    let ClientFrame::Heartbeat { ts } = peer1.next_frame().await else {
        panic!("预期首次心跳");
    };
    peer1.send(&ServerFrame::HeartbeatAck { ts });

    wake_tx.send_modify(|s| *s = s.wrapping_add(1));
    let ClientFrame::Heartbeat { ts: probe_ts } = peer1.next_frame().await else {
        panic!("预期唤醒探活心跳");
    };
    // 等待替代建连任务真正启动，随后老连接先回 Pong，替代任务必须立即被取消。
    timeout(BOUND, started.notified())
        .await
        .expect("替代建连应启动");
    peer1.send(&ServerFrame::HeartbeatAck { ts: probe_ts });
    if !dropped.load(Ordering::Acquire) {
        timeout(BOUND, drop_notify.notified())
            .await
            .expect("老连接回包后替代建连必须被取消");
    }

    let _ = cancel_tx.send(true);
    let _ = timeout(BOUND, join).await;
}

#[tokio::test]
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

    finish_hello(&mut peer1, 1).await;
    wait_state(&mut events, |s| {
        matches!(s, ConnectionState::Connected { .. })
    })
    .await;
    let ClientFrame::Heartbeat { ts } = peer1.next_frame().await else {
        panic!("预期首次心跳");
    };
    peer1.send(&ServerFrame::HeartbeatAck { ts });
    let epoch = state_rx.borrow().1;

    let (reply_tx, reply_rx) = oneshot::channel();
    rpc_tx
        .send(PendingRpc {
            session_epoch: epoch,
            command: Command::ListLinks,
            deadline: tokio::time::Instant::now() + Duration::from_secs(5),
            reply_tx,
        })
        .await
        .expect("提交在途请求");
    let ClientFrame::Request { id, .. } = peer1.next_frame().await else {
        panic!("预期 RPC 请求帧");
    };

    // 静默达到 50ms 阈值后自动触发第 1 次探活，且不会等待 60s 心跳周期。
    let ClientFrame::Heartbeat { ts: p1 } = peer1.next_frame().await else {
        panic!("在途请求静默应触发主动探活");
    };
    let first_probe_at = tokio::time::Instant::now();
    peer1.send(&ServerFrame::HeartbeatAck { ts: p1 });

    // 第 2 次探活必须受 120ms cooldown 节流保护，不形成风暴。
    let ClientFrame::Heartbeat { ts: p2 } = peer1.next_frame().await else {
        panic!("持续静默冷却到期后应再次探活");
    };
    assert!(
        first_probe_at.elapsed() >= Duration::from_millis(90),
        "探活必须受最小间隔节流，实际间隔: {:?}",
        first_probe_at.elapsed()
    );
    peer1.send(&ServerFrame::HeartbeatAck { ts: p2 });
    peer1.send(&ServerFrame::Response {
        id,
        result: RpcResult::Ok(Box::new(Reply::Links { links: vec![] })),
    });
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
    wake_tx.send_modify(|s| *s = s.wrapping_add(1));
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
    wake_tx.send_modify(|s| *s = s.wrapping_add(1));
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
    let ClientFrame::Heartbeat { ts } = relay_peer.next_frame().await else {
        panic!("预期中继首次心跳");
    };
    relay_peer.send(&ServerFrame::HeartbeatAck { ts });
    let epoch = state_rx.borrow().1;

    // 切换前在 Relay 上发出一条在途 RPC，暂不回复，待 LAN 回切完成后再回包验证无丢弃。
    let (reply_tx, reply_rx) = oneshot::channel();
    rpc_tx
        .send(PendingRpc {
            session_epoch: epoch,
            command: Command::ListLinks,
            deadline: tokio::time::Instant::now() + Duration::from_secs(5),
            reply_tx,
        })
        .await
        .expect("提交中继在途 RPC");
    let ClientFrame::Request {
        id: relay_req_id, ..
    } = relay_peer.next_frame().await
    else {
        panic!("预期请求走中继");
    };

    // 后台 LAN 探优完成握手后无缝回切至 Lan，且不产生任何 Reconnecting/Disconnected。
    finish_hello(&mut lan_peer, 2).await;
    wait_state(&mut events, |s| {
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

    // 中继上的在途 RPC 依然正常收到回复，随后中继通道被优雅关闭。
    relay_peer.send(&ServerFrame::Response {
        id: relay_req_id,
        result: RpcResult::Ok(Box::new(Reply::Links { links: vec![] })),
    });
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
    // 用两轮稳态心跳事件驱动等待，确认期间从未触发任何 LAN 探测。
    for _ in 0..2 {
        let ClientFrame::Heartbeat { ts } = relay_peer.next_frame().await else {
            panic!("预期中继心跳");
        };
        relay_peer.send(&ServerFrame::HeartbeatAck { ts });
    }
    assert_eq!(lan_dials.load(Ordering::Relaxed), 0);

    let _ = cancel_tx.send(true);
    let _ = timeout(BOUND, join).await;
}

#[tokio::test]
async fn replacement_cutover_drains_inflight_rpc_and_isolates_frame_slots() {
    use mesh_protocol::{Event, EventEnvelope};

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
        frames,
        rpc_tx,
        cancel_tx,
        wake_tx,
        join,
    } = spawn_test_conn(dialer, lan_config(), timing);

    finish_hello(&mut peer1, 1).await;
    wait_state(&mut events, |s| {
        matches!(s, ConnectionState::Connected { .. })
    })
    .await;
    let ClientFrame::Heartbeat { ts } = peer1.next_frame().await else {
        panic!("预期首次心跳");
    };
    peer1.send(&ServerFrame::HeartbeatAck { ts });
    let epoch = state_rx.borrow().1;

    // 附着标签页并在旧连接上提交一条高延迟在途 RPC。
    let (attach_tx, attach_rx) = oneshot::channel();
    rpc_tx
        .send(PendingRpc {
            session_epoch: epoch,
            command: Command::WebCdpAttach {
                tab_id: "t1".into(),
                session_id: "s1".into(),
                ws_url: String::new(),
                max_width: 100,
                max_height: 100,
                device_scale_factor: None,
                mobile: None,
            },
            deadline: tokio::time::Instant::now() + Duration::from_secs(5),
            reply_tx: attach_tx,
        })
        .await
        .expect("提交附着");
    let ClientFrame::Request { id: attach_id, .. } = peer1.next_frame().await else {
        panic!("预期附着请求");
    };
    peer1.send(&ServerFrame::Response {
        id: attach_id,
        result: RpcResult::Ok(Box::new(Reply::Ok)),
    });
    assert!(matches!(timeout(BOUND, attach_rx).await, Ok(Ok(Ok(_)))));

    let (rpc_reply_tx, rpc_reply_rx) = oneshot::channel();
    rpc_tx
        .send(PendingRpc {
            session_epoch: epoch,
            command: Command::ListLinks,
            deadline: tokio::time::Instant::now() + Duration::from_secs(5),
            reply_tx: rpc_reply_tx,
        })
        .await
        .expect("提交在途 RPC");
    let ClientFrame::Request { id: slow_id, .. } = peer1.next_frame().await else {
        panic!("预期在途请求");
    };

    let make_frame = |tag: &str| ServerFrame::Event {
        envelope: EventEnvelope {
            seq: 0,
            ts: 1,
            session_id: Some("s1".into()),
            event: Event::WebScreencastFrame {
                tab_id: "t1".into(),
                target_url: String::new(),
                title: String::new(),
                image_base64: tag.into(),
                width: 100,
                height: 100,
                frame_id: None,
            },
        },
    };

    // 唤醒后旧连接不回心跳，新连接 30ms 后完成握手接管（ReplacementDone）。
    wake_tx.send_modify(|s| *s = s.wrapping_add(1));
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

    // 排空期旧连接晚到的画面帧必须被忽略，但旧连接上的在途 RPC 响应必须安全送达。
    peer1.send(&make_frame("stale-from-old"));
    peer1.send(&ServerFrame::Response {
        id: slow_id,
        result: RpcResult::Ok(Box::new(Reply::Links { links: vec![] })),
    });
    assert!(matches!(
        timeout(BOUND, rpc_reply_rx)
            .await
            .expect("等待旧连接排空响应"),
        Ok(Ok(Reply::Links { .. }))
    ));

    // 新连接推来新画面帧必须立即被消费且只能收到新帧（无孤儿票据死锁、无旧帧污染）。
    peer2.send(&make_frame("fresh-from-new"));
    let (hub, env) = timeout(BOUND, frames.recv())
        .await
        .expect("等待新连接画面帧");
    assert_eq!(hub, "hub-r");
    match env.event {
        Event::WebScreencastFrame { image_base64, .. } => {
            assert_eq!(image_base64, "fresh-from-new");
        }
        other => panic!("预期画面帧，实际: {other:?}"),
    }

    let _ = cancel_tx.send(true);
    let _ = timeout(BOUND, join).await;
}
