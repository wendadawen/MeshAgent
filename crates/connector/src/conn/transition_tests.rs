use crate::conn::{ConnTiming, ConnectionProfile, test_harness::*};
use crate::pool::HubPool;
use crate::traits::{ConnectionState, ConnectionVia, NetworkMode};
use mesh_protocol::{ClientFrame, Command, ServerFrame};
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
async fn wake_keeps_new_rpc_until_route_is_ready() {
    let (ch1, mut p1) = mock_pair("dead");
    let (ch2, mut p2) = mock_pair("good");
    let d = ScriptedDialer::single(ch1);
    d.push_lan(DialStep::Ready(ch2));
    let pool = Arc::new(HubPool::with_timing(d, mobile()));
    let mut ev = pool.subscribe();
    pool.connect(auto_config(NetworkMode::Auto)).await.unwrap();
    finish_hello(&mut p1, 1).await;
    let ClientFrame::Heartbeat { ts } = p1.next_frame().await else {
        panic!()
    };
    p1.send(&ServerFrame::HeartbeatAck {
        ts,
        lan_addrs: vec![],
    });
    wait_state(&mut ev, |s| {
        matches!(
            s,
            ConnectionState::Connected {
                latency_ms: Some(_),
                ..
            }
        )
    })
    .await;
    let p = pool.clone();
    let read = tokio::spawn(async move { p.send_command("hub-r", Command::ListLinks).await });
    assert!(matches!(p1.next_frame().await, ClientFrame::Request { .. }));
    let start = Instant::now();
    pool.connect(auto_config(NetworkMode::Auto)).await.unwrap();
    assert!(matches!(
        p1.next_frame().await,
        ClientFrame::Heartbeat { .. }
    ));
    let p = pool.clone();
    let old = tokio::spawn(async move { p.send_command("hub-r", Command::StopHub).await });

    finish_hello(&mut p2, 2).await;
    wait_state(&mut ev, |s| {
        matches!(s, ConnectionState::Connected { latest_seq: 2, .. })
    })
    .await;
    let swapped = start.elapsed();
    assert!(swapped < Duration::from_secs(1));
    assert!(p1.try_next_raw().is_err());
    for expected in [Command::ListLinks, Command::StopHub] {
        let ClientFrame::Request { id, command } = p2.next_frame().await else {
            panic!()
        };
        assert_eq!(command, expected);
        p2.send(&empty_links_response(id));
    }
    assert!(timeout(BOUND, read).await.unwrap().unwrap().is_ok());
    assert!(timeout(BOUND, old).await.unwrap().unwrap().is_ok());
    assert!(start.elapsed() < Duration::from_secs(1));
    pool.disconnect("hub-r").await.unwrap();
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
async fn lan_ready_after_headstart() {
    use mesh_transport::{Channel, Dialer, Endpoint, TransportError};
    use std::sync::Mutex;
    struct D {
        lan: Mutex<Option<Box<MockChannel>>>,
        relay: Mutex<Option<Box<MockChannel>>>,
        release: tokio::sync::Notify,
    }
    #[async_trait::async_trait]
    impl Dialer for D {
        async fn connect(&self, e: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            match e {
                Endpoint::LanWs { .. } => {
                    self.release.notified().await;
                    Ok(self.lan.lock().unwrap().take().unwrap())
                }
                _ => Ok(self.relay.lock().unwrap().take().unwrap()),
            }
        }
    }
    let (relay, mut r) = mock_pair("relay");
    let (lan, mut l) = mock_pair("lan");
    let d = Arc::new(D {
        lan: Mutex::new(Some(lan)),
        relay: Mutex::new(Some(relay)),
        release: tokio::sync::Notify::new(),
    });
    let start = Instant::now();
    let mut cfg = auto_config(NetworkMode::Auto);
    cfg.lan_urls = vec!["ws://192.168.1.2:9000/ws".to_owned()];
    let mut c = spawn_test_conn(d.clone(), cfg, mobile());
    connect_and_ack(&mut r, &mut c.events, &c.state_rx, 1).await;
    let relay_at = start.elapsed();
    advance(Duration::from_millis(100)).await;
    d.release.notify_one();
    finish_hello(&mut l, 1).await;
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
    assert!(start.elapsed() - relay_at < Duration::from_secs(1));
    let _ = c.cancel_tx.send(true);
    timeout(BOUND, c.join).await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn old_drain_survives_on_new_link_error() {
    let (relay, mut r) = mock_pair("relay");
    let (lan, mut l) = mock_pair("lan");
    let d = Arc::new(ScriptedDialer::new());
    d.push_lan(DialStep::Err("5G"));
    d.push_relay(DialStep::Ready(relay));
    d.push_lan(DialStep::Ready(lan));
    let pool = Arc::new(HubPool::with_timing(d, mobile()));
    let mut ev = pool.subscribe();
    pool.connect(auto_config(NetworkMode::Auto)).await.unwrap();
    finish_hello(&mut r, 1).await;
    let ClientFrame::Heartbeat { ts } = r.next_frame().await else {
        panic!()
    };
    r.send(&ServerFrame::HeartbeatAck {
        ts,
        lan_addrs: vec![],
    });
    wait_state(&mut ev, |s| {
        matches!(
            s,
            ConnectionState::Connected {
                latency_ms: Some(_),
                ..
            }
        )
    })
    .await;
    let p = pool.clone();
    let old = tokio::spawn(async move { p.send_command("hub-r", Command::ListLinks).await });
    let ClientFrame::Request { id, .. } = r.next_frame().await else {
        panic!()
    };
    pool.wake_active();
    let ClientFrame::Heartbeat { ts } = r.next_frame().await else {
        panic!()
    };
    r.send(&ServerFrame::HeartbeatAck {
        ts,
        lan_addrs: vec![],
    });
    finish_hello(&mut l, 1).await;
    wait_state(&mut ev, |s| {
        matches!(
            s,
            ConnectionState::Connected {
                via: ConnectionVia::Lan,
                ..
            }
        )
    })
    .await;
    l.close_inbound();
    wait_state(&mut ev, |s| {
        matches!(s, ConnectionState::Reconnecting { .. })
    })
    .await;
    r.send(&empty_links_response(id));
    assert!(timeout(BOUND, old).await.unwrap().unwrap().is_ok());
    r.wait_closed().await;
    pool.disconnect("hub-r").await.unwrap();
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
async fn diag_no_slot() {
    let (lan, _l) = mock_pair("lan");
    let mut cfg = auto_config(NetworkMode::LanOnly);
    cfg.relay_url = None;
    let report = crate::diagnose::diagnose_hub(ScriptedDialer::single(lan), &cfg, None).await;
    assert!(!report.summary.contains("切回"));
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
