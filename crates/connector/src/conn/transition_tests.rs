use crate::conn::{ConnTiming, ConnectionProfile, test_harness::*};
use crate::traits::{ConnectionState, ConnectionVia, NetworkMode};
use mesh_protocol::{ClientFrame, ServerFrame};
use std::sync::{Arc, atomic::Ordering};
use tokio::time::{Duration, Instant, advance, timeout};

fn mobile() -> ConnTiming {
    ConnTiming::for_profile(ConnectionProfile::Mobile)
}

#[tokio::test(start_paused = true)]
async fn lan_welcome_without_ack() {
    let dialer = Arc::new(ScriptedDialer::new());
    let (relay, mut r) = mock_pair("relay");
    dialer.push_relay(DialStep::Ready(relay));
    let (lan, mut peer) = mock_pair("lan");
    let (retry, _bad) = mock_pair("lan");
    dialer.push_lan(DialStep::Ready(lan));
    dialer.push_lan(DialStep::Ready(retry));
    let mut c = spawn_test_conn(dialer.clone(), auto_config(NetworkMode::Auto), mobile());
    finish_hello(&mut peer, 1).await;
    assert!(matches!(
        peer.next_frame().await,
        ClientFrame::Heartbeat { .. }
    ));
    advance(Duration::from_secs(26)).await;
    wait_state(&mut c.events, |s| {
        matches!(s, ConnectionState::Reconnecting { attempt: 1 })
    })
    .await;
    finish_hello(&mut r, 2).await;
    assert_eq!(dialer.relay_dials.load(Ordering::Relaxed), 1);
    let _ = c.cancel_tx.send(true);
    timeout(BOUND, c.join).await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn soft_wake_keeps_lan_return() {
    let (relay, mut r) = mock_pair("relay");
    let (lan, mut l) = mock_pair("lan");
    let d = Arc::new(ScriptedDialer::new());
    d.push_lan(DialStep::Err("not reachable"));
    d.push_relay(DialStep::Ready(relay));
    d.push_lan(DialStep::Ready(lan));
    let mut c = spawn_test_conn(d.clone(), auto_config(NetworkMode::Auto), mobile());
    connect_and_ack(&mut r, &mut c.events, &c.state_rx, 1).await;
    c.wake_tx.send_modify(crate::conn::WakeSignal::bump_network);
    let ClientFrame::Heartbeat { ts } = r.next_frame().await else {
        panic!()
    };
    r.send(&ServerFrame::HeartbeatAck {
        ts,
        lan_addrs: vec![],
    });
    assert!(matches!(l.next_frame().await, ClientFrame::Hello { .. }));
    c.wake_tx.send_modify(|_| {});
    let ClientFrame::Heartbeat { ts } = r.next_frame().await else {
        panic!()
    };
    r.send(&ServerFrame::HeartbeatAck {
        ts,
        lan_addrs: vec![],
    });
    wait_state(&mut c.events, |s| {
        matches!(s, ConnectionState::Connected { .. })
    })
    .await;
    advance(Duration::from_secs(1)).await;
    l.send(&welcome_frame(2));
    wait_state(&mut c.events, |s| {
        matches!(
            s,
            ConnectionState::Connected {
                via: ConnectionVia::Lan,
                ..
            }
        )
    })
    .await;
    assert_eq!(d.lan_dials.load(Ordering::Relaxed), 2);
    let _ = c.cancel_tx.send(true);
    timeout(BOUND, c.join).await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn rewake_first_attempt() {
    let (lan, mut l) = mock_pair("lan");
    let (lan2, mut l2) = mock_pair("lan");
    let d = ScriptedDialer::single(lan);
    d.push_lan(DialStep::Ready(lan2));
    let mut c = spawn_test_conn(d.clone(), auto_config(NetworkMode::Auto), mobile());
    finish_hello(&mut l, 1).await;
    let _ = l.next_frame().await;
    l.close_inbound();
    wait_state(&mut c.events, |s| {
        matches!(s, ConnectionState::Reconnecting { attempt: 1 })
    })
    .await;
    finish_hello(&mut l2, 1).await;
    let _ = l2.next_frame().await;
    l2.close_inbound();
    wait_state(&mut c.events, |s| {
        matches!(s, ConnectionState::Reconnecting { attempt: 2 })
    })
    .await;
    let _ = c.cancel_tx.send(true);
    timeout(BOUND, c.join).await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn hotspot_off_network_callback() {
    let (lan, mut l) = mock_pair("lan");
    let (relay, mut r) = mock_pair("relay");
    let d = ScriptedDialer::single(lan);
    d.push_relay(DialStep::Ready(relay));
    let mut c = spawn_test_conn(d.clone(), auto_config(NetworkMode::Auto), mobile());
    connect_and_ack(&mut l, &mut c.events, &c.state_rx, 1).await;
    let start = Instant::now();
    c.wake_tx.send_modify(crate::conn::WakeSignal::bump_network);
    let _ = l.next_frame().await;
    finish_hello(&mut r, 2).await;
    wait_state(&mut c.events, |s| {
        matches!(
            s,
            ConnectionState::Connected {
                via: ConnectionVia::Relay,
                ..
            }
        )
    })
    .await;
    assert!(start.elapsed() < Duration::from_secs(1));
    let _ = c.cancel_tx.send(true);
    timeout(BOUND, c.join).await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn soft_wake_keeps_welcome_wait() {
    let (lan, mut l) = mock_pair("lan");
    let d = ScriptedDialer::single(lan);
    let mut c = spawn_test_conn(d.clone(), auto_config(NetworkMode::Auto), mobile());
    assert!(matches!(l.next_frame().await, ClientFrame::Hello { .. }));
    c.wake_tx.send_modify(|_| {});
    tokio::task::yield_now().await;
    l.send(&welcome_frame(1));
    wait_state(&mut c.events, |s| {
        matches!(s, ConnectionState::Connected { .. })
    })
    .await;
    assert_eq!(d.lan_dials.load(Ordering::Relaxed), 1);
    let _ = c.cancel_tx.send(true);
    timeout(BOUND, c.join).await.unwrap().unwrap();
}
