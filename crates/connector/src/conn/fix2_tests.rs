//! v0.8.50 第二轮 `conn` 簇修复回归测试（零固定 sleep，纯确定性模拟与虚拟时钟）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{
    ErrorCode, ErrorPayload, PROTOCOL_VERSION, Reply, RpcResult, ServerFrame, ServerInfo,
};
use mesh_transport::{Channel, Dialer, Endpoint, TransportError};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use super::beat::{Beat, BeatSpec, advance_beat_on_timeout};
use super::io::{ConnIo, Pending, PendingWaiter, fail_pending};
use super::pair::redeem_pairing_once;
use super::routes::dial_candidates_with_head_start;
use super::switchback::SwitchbackState;
use super::test_harness::{MockChannel, SendGateMode, mock_pair};
use super::{ConnArgs, ConnTiming, SessionEnd, spawn_conn};
use crate::traits::{ConnectionState, ConnectionVia, ConnectorError, HubConfig, NetworkMode};

fn server_info(name: &str) -> ServerInfo {
    ServerInfo {
        node_id: "hub-1".into(),
        name: name.into(),
        version: "0.8.50".into(),
        platform: "macos".into(),
        data_dir: "/tmp".into(),
        log_path: "/tmp/s.log".into(),
    }
}

fn auto_cfg() -> HubConfig {
    HubConfig {
        hub_id: "hub-1".into(),
        name: "Hub".into(),
        lan_urls: vec!["ws://10.0.0.1:1/ws".into()],
        relay_url: Some("wss://relay.example.test/ws".into()),
        hub_pub_key: Some("pk".into()),
        token: Some("tok".into()),
        network_mode: NetworkMode::Auto,
    }
}

#[tokio::test(start_paused = true)]
async fn v50_576_write_progress_extension_respects_probe_deadline_cap() {
    let (_gate_tx, gate_rx) = oneshot::channel();
    let (ch, _peer) = mock_pair("slow-drip");
    let ch = ch.with_send_gate(SendGateMode::Any, gate_rx, None);
    let mut io = ConnIo::start(Box::new(ch));
    let start = Instant::now();
    let cap = start + Duration::from_secs(4);
    let mut last_ts = 0;
    let mut seq = 0;
    let mut beat = Beat::send(
        &io,
        &mut last_ts,
        &mut seq,
        BeatSpec {
            sent_at: start,
            deadline: cap,
            is_probe: true,
            race_at: None,
            fresh_after: None,
        },
    )
    .expect("send beat");
    if let Beat::Pending(p) = &mut beat {
        p.deadline_cap = Some(cap);
    }
    // 推进到 cap 并模拟写进度持续刷新：不得突破 deadline_cap。
    tokio::time::advance(Duration::from_secs(4)).await;
    io.note_write_progress_for_test();
    let res = advance_beat_on_timeout(
        &mut beat,
        &io,
        Instant::now(),
        Duration::from_secs(15),
        Duration::from_secs(4),
    );
    assert!(matches!(res, Err(SessionEnd::Lost(_))));
    io.abort_tasks();
}

#[test]
fn v50_579_switchback_on_wake_throttles_backoff_resets() {
    let timing = ConnTiming::default();
    let base = Instant::now();
    let mut sw = SwitchbackState::default();
    sw.on_entered_relay(base, &timing);
    sw.on_probe_failed(base, &timing);
    assert_eq!(sw.failures(), 1);
    let first_wake = base + Duration::from_secs(1);
    sw.on_wake(first_wake);
    assert_eq!(sw.failures(), 0);
    sw.on_probe_failed(first_wake + Duration::from_secs(1), &timing);
    sw.on_probe_failed(first_wake + Duration::from_secs(2), &timing);
    sw.on_wake(first_wake + Duration::from_secs(5));
    assert_eq!(sw.failures(), 2);
    sw.on_wake(first_wake + Duration::from_secs(31));
    assert_eq!(sw.failures(), 0);
}

#[tokio::test]
async fn v50_310_fail_pending_preserves_rejected_unauthorized_code() {
    let (tx, rx) = oneshot::channel();
    let mut pending = Pending::new();
    pending.insert(
        1,
        PendingWaiter {
            reply_tx: tx,
            submitted_at: Instant::now(),
        },
    );
    fail_pending(
        pending,
        "h1",
        &SessionEnd::Rejected(ErrorPayload::new(ErrorCode::Unauthorized, "revoked")),
    );
    match rx.await.expect("reply") {
        Err(ConnectorError::Remote(err)) => assert_eq!(err.code, ErrorCode::Unauthorized),
        other => panic!("expected Remote(Unauthorized), got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn v50_309_relay_key_mismatch_does_not_abort_healthy_lan_dial() {
    struct RaceDialer {
        relay_failed: watch::Sender<bool>,
    }
    #[async_trait]
    impl Dialer for RaceDialer {
        async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            match endpoint {
                Endpoint::WssRelay { .. } => {
                    let _ = self.relay_failed.send_replace(true);
                    Err(TransportError::PublicKeyMismatch("relay bad".into()))
                }
                Endpoint::LanWs { .. } => {
                    let mut rx = self.relay_failed.subscribe();
                    let _ = rx.wait_for(|failed| *failed).await;
                    tokio::task::yield_now().await;
                    Ok(mock_pair("lan-ok").0)
                }
            }
        }
    }
    let (relay_failed, _) = watch::channel(false);
    let dialer: Arc<dyn Dialer> = Arc::new(RaceDialer { relay_failed });
    let (_ch, via) = dial_candidates_with_head_start(
        &dialer,
        &auto_cfg(),
        Duration::from_secs(2),
        ConnTiming::default().lan_head_start,
        true,
        None,
    )
    .await
    .ok()
    .expect("健康 LAN 应胜出");
    assert_eq!(via, ConnectionVia::Lan);
}

#[tokio::test(start_paused = true)]
async fn v50_832_pair_falls_back_to_relay_on_lan_post_noise_blackhole() {
    struct PairDialer {
        lan_ch: StdMutex<Option<Box<MockChannel>>>,
        relay_ch: StdMutex<Option<Box<MockChannel>>>,
    }
    #[async_trait]
    impl Dialer for PairDialer {
        async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            match endpoint {
                Endpoint::LanWs { .. } => self
                    .lan_ch
                    .lock()
                    .unwrap()
                    .take()
                    .map(|c| c as Box<dyn Channel>)
                    .ok_or_else(|| TransportError::Connect("used".into())),
                Endpoint::WssRelay { .. } => self
                    .relay_ch
                    .lock()
                    .unwrap()
                    .take()
                    .map(|c| c as Box<dyn Channel>)
                    .ok_or_else(|| TransportError::Connect("used".into())),
            }
        }
    }
    let (lan_ch, _lan_blackhole_peer) = mock_pair("lan-blackhole");
    let (relay_ch, mut relay_peer) = mock_pair("relay-ok");
    let dialer = Arc::new(PairDialer {
        lan_ch: StdMutex::new(Some(lan_ch)),
        relay_ch: StdMutex::new(Some(relay_ch)),
    });
    let task = tokio::spawn(async move {
        let _ = relay_peer.next_frame().await;
        relay_peer.send(&ServerFrame::Welcome {
            protocol_version: PROTOCOL_VERSION,
            server: server_info("Hub"),
            latest_seq: 0,
            link: None,
            lan_addrs: Vec::new(),
        });
        let _ = relay_peer.next_frame().await;
        relay_peer.send(&ServerFrame::Response {
            id: 1,
            result: RpcResult::Ok(Box::new(Reply::Paired {
                token: "pair-tok".into(),
            })),
        });
    });
    // handshake_timeout 设为 150ms，避免触发 MockPeer 内部 BOUND(2s) 虚拟时钟超时。
    let tok = redeem_pairing_once(
        dialer,
        &auto_cfg(),
        "123456",
        "Mac",
        ConnTiming {
            handshake_timeout: Duration::from_millis(150),
            ..Default::default()
        },
    )
    .await
    .expect("配对遇 LAN 黑洞应自动回退 Relay 成功");
    assert_eq!(tok.0, "pair-tok");
    let _ = task.await;
}

#[tokio::test(start_paused = true)]
async fn v50_830_lan_handshake_blackhole_degrades_lan_and_connects_relay() {
    let (lan_ch, _lan_peer) = mock_pair("lan-blackhole");
    let (relay_ch, mut relay_peer) = mock_pair("relay-ok");
    let relay_dials = Arc::new(AtomicUsize::new(0));
    struct D {
        lan: StdMutex<Option<Box<MockChannel>>>,
        relay: StdMutex<Option<Box<MockChannel>>>,
        relay_dials: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl Dialer for D {
        async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            match endpoint {
                Endpoint::LanWs { .. } => self
                    .lan
                    .lock()
                    .unwrap()
                    .take()
                    .map(|c| c as Box<dyn Channel>)
                    .ok_or_else(|| TransportError::Connect("lan down".into())),
                Endpoint::WssRelay { .. } => {
                    self.relay_dials.fetch_add(1, Ordering::Relaxed);
                    self.relay
                        .lock()
                        .unwrap()
                        .take()
                        .map(|c| c as Box<dyn Channel>)
                        .ok_or_else(|| TransportError::Connect("relay down".into()))
                }
            }
        }
    }
    let dialer: Arc<dyn Dialer> = Arc::new(D {
        lan: StdMutex::new(Some(lan_ch)),
        relay: StdMutex::new(Some(relay_ch)),
        relay_dials: Arc::clone(&relay_dials),
    });
    let (state_tx, mut state_rx) = watch::channel((ConnectionState::Connecting, 0));
    let (_rpc_tx, rpc_rx) = mpsc::channel(8);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (_wake_tx, wake_rx) = watch::channel(crate::conn::WakeSignal::default());
    let timing = ConnTiming {
        handshake_timeout: Duration::from_millis(200),
        ..ConnTiming::default()
    };
    let handle = spawn_conn(
        ConnArgs {
            config: auto_cfg(),
            dialer,
            events_tx: crate::pool::EventBus::new(16),
            cursors: Arc::new(StdMutex::new(HashMap::new())),
            active_gens: Arc::new(StdMutex::new(HashMap::from([("hub-1".into(), 1)]))),
            hub_names: Arc::new(StdMutex::new(HashMap::new())),
            hub_lan_urls: Arc::new(StdMutex::new(HashMap::new())),
            conn_gen: 1,
            live_conn_gen: Arc::new(AtomicU64::new(1)),
            initial_seq: 0,
            initial_synced: false,
            timing,
        },
        state_tx,
        rpc_rx,
        cancel_rx,
        wake_rx,
    );
    let relay_task = tokio::spawn(async move {
        let _ = relay_peer.next_frame().await;
        relay_peer.send(&ServerFrame::Welcome {
            protocol_version: PROTOCOL_VERSION,
            server: server_info("Hub"),
            latest_seq: 1,
            link: None,
            lan_addrs: Vec::new(),
        });
        relay_peer
    });
    tokio::time::advance(Duration::from_millis(250)).await;
    let state = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let (s, _) = state_rx.borrow().clone();
            if matches!(
                s,
                ConnectionState::Connected {
                    via: ConnectionVia::Relay,
                    ..
                }
            ) {
                break s;
            }
            state_rx.changed().await.expect("state");
        }
    })
    .await
    .expect("应立即回退 Relay");
    assert!(matches!(
        state,
        ConnectionState::Connected {
            via: ConnectionVia::Relay,
            ..
        }
    ));
    assert!(relay_dials.load(Ordering::Relaxed) >= 1);
    let _ = cancel_tx.send(true);
    let _ = handle.await;
    let _ = relay_task.await;
}

#[tokio::test(start_paused = true)]
async fn v50_146_pre_swap_name_rev_blocks_old_drain_hub_settings_rollback() {
    let hub_names = Arc::new(StdMutex::new(HashMap::from([(
        "h1".into(),
        (1u64, "Old".into()),
    )])));
    let active_gens = Arc::new(StdMutex::new(HashMap::from([("h1".into(), 1u64)])));
    let (state_tx, _state_rx) = watch::channel((ConnectionState::Connecting, 0));
    let (ch, peer) = mock_pair("old-drain");
    let io = ConnIo::start(ch);
    let (tx, rx) = oneshot::channel();
    let mut pending = Pending::new();
    pending.insert(
        1,
        PendingWaiter {
            reply_tx: tx,
            submitted_at: Instant::now(),
        },
    );
    let mut drain_tasks = tokio::task::JoinSet::new();
    hub_names
        .lock()
        .unwrap()
        .insert("h1".into(), (2u64, "New".into()));
    super::probe::spawn_drain_healthy_conn(
        &mut drain_tasks,
        io,
        pending,
        super::probe::DrainContext {
            hub_names: Arc::clone(&hub_names),
            active_gens,
            state_tx,
            conn_gen: 1,
            base_name_rev: Some(1u64),
            hub_id: "h1".into(),
        },
        Duration::from_secs(5),
    );
    let settings: mesh_protocol::HubSettings = serde_json::from_value(serde_json::json!({
        "name": "Old",
        "idle_minutes": 30
    }))
    .expect("settings");
    peer.send(&ServerFrame::Response {
        id: 1,
        result: RpcResult::Ok(Box::new(Reply::HubSettings(settings))),
    });
    assert!(rx.await.expect("reply").is_ok());
    assert_eq!(hub_names.lock().unwrap().get("h1").unwrap().1, "New");
    while drain_tasks.join_next().await.is_some() {}
}

#[tokio::test(start_paused = true)]
async fn v50_831_lan_steady_heartbeat_blackhole_degrades_lan_to_relay() {
    let (lan_ch, mut lan_peer) = mock_pair("lan-steady-blackhole");
    let (relay_ch, mut relay_peer) = mock_pair("relay-ok");
    let relay_dials = Arc::new(AtomicUsize::new(0));
    struct D {
        lan: StdMutex<Option<Box<MockChannel>>>,
        relay: StdMutex<Option<Box<MockChannel>>>,
        relay_dials: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl Dialer for D {
        async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            match endpoint {
                Endpoint::LanWs { .. } => self
                    .lan
                    .lock()
                    .unwrap()
                    .take()
                    .map(|c| c as Box<dyn Channel>)
                    .ok_or_else(|| TransportError::Connect("lan down".into())),
                Endpoint::WssRelay { .. } => {
                    self.relay_dials.fetch_add(1, Ordering::Relaxed);
                    self.relay
                        .lock()
                        .unwrap()
                        .take()
                        .map(|c| c as Box<dyn Channel>)
                        .ok_or_else(|| TransportError::Connect("relay down".into()))
                }
            }
        }
    }
    let dialer: Arc<dyn Dialer> = Arc::new(D {
        lan: StdMutex::new(Some(lan_ch)),
        relay: StdMutex::new(Some(relay_ch)),
        relay_dials: Arc::clone(&relay_dials),
    });
    let (state_tx, mut state_rx) = watch::channel((ConnectionState::Connecting, 0));
    let (_rpc_tx, rpc_rx) = mpsc::channel(8);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (_wake_tx, wake_rx) = watch::channel(crate::conn::WakeSignal::default());
    let timing = ConnTiming {
        heartbeat_interval: Duration::from_millis(50),
        heartbeat_timeout: Duration::from_millis(80),
        backoff_initial: Duration::from_millis(50),
        ..ConnTiming::default()
    };
    let handle = spawn_conn(
        ConnArgs {
            config: auto_cfg(),
            dialer,
            events_tx: crate::pool::EventBus::new(16),
            cursors: Arc::new(StdMutex::new(HashMap::new())),
            active_gens: Arc::new(StdMutex::new(HashMap::from([("hub-1".into(), 1)]))),
            hub_names: Arc::new(StdMutex::new(HashMap::new())),
            hub_lan_urls: Arc::new(StdMutex::new(HashMap::new())),
            conn_gen: 1,
            live_conn_gen: Arc::new(AtomicU64::new(1)),
            initial_seq: 0,
            initial_synced: false,
            timing,
        },
        state_tx,
        rpc_rx,
        cancel_rx,
        wake_rx,
    );
    let lan_task = tokio::spawn(async move {
        let _ = lan_peer.next_frame().await;
        lan_peer.send(&ServerFrame::Welcome {
            protocol_version: PROTOCOL_VERSION,
            server: server_info("Hub"),
            latest_seq: 1,
            link: None,
            lan_addrs: Vec::new(),
        });
        lan_peer
    });
    let relay_task = tokio::spawn(async move {
        let _ = relay_peer.next_frame().await;
        relay_peer.send(&ServerFrame::Welcome {
            protocol_version: PROTOCOL_VERSION,
            server: server_info("Hub"),
            latest_seq: 1,
            link: None,
            lan_addrs: Vec::new(),
        });
        relay_peer
    });
    let state = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (s, _) = state_rx.borrow().clone();
            if matches!(
                s,
                ConnectionState::Connected {
                    via: ConnectionVia::Relay,
                    ..
                }
            ) {
                break s;
            }
            state_rx.changed().await.expect("state");
        }
    })
    .await
    .expect("LAN 稳态黑洞心跳超时后应降级切向 Relay");
    assert!(matches!(
        state,
        ConnectionState::Connected {
            via: ConnectionVia::Relay,
            ..
        }
    ));
    assert!(relay_dials.load(Ordering::Relaxed) >= 1);
    let _ = cancel_tx.send(true);
    let _ = handle.await;
    let _ = lan_task.await;
    let _ = relay_task.await;
}

#[tokio::test(start_paused = true)]
async fn prefer_relay_gives_relay_generous_head_start_past_short_lan_window() {
    struct SlowRelayFastLan {
        lan_started: Arc<AtomicUsize>,
        relay_gate: StdMutex<Option<oneshot::Receiver<()>>>,
    }
    #[async_trait]
    impl Dialer for SlowRelayFastLan {
        async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            match endpoint {
                Endpoint::LanWs { .. } => {
                    self.lan_started.fetch_add(1, Ordering::SeqCst);
                    Ok(mock_pair("lan").0)
                }
                Endpoint::WssRelay { .. } => {
                    let rx = self.relay_gate.lock().unwrap().take();
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                    Ok(mock_pair("relay").0)
                }
            }
        }
    }
    let lan_started = Arc::new(AtomicUsize::new(0));
    let (gate_tx, gate_rx) = oneshot::channel();
    let dialer: Arc<dyn Dialer> = Arc::new(SlowRelayFastLan {
        lan_started: Arc::clone(&lan_started),
        relay_gate: StdMutex::new(Some(gate_rx)),
    });
    let cfg = auto_cfg();
    let dial = super::routes::dial_candidates_with_head_start(
        &dialer,
        &cfg,
        Duration::from_secs(10),
        Duration::from_millis(300),
        true,
        None,
    );
    tokio::pin!(dial);
    // 推进 800ms（已远超 300ms LAN 窗口，仍在降级期 5s Relay 先发窗口内）：LAN 不得提前抢跑。
    assert!(
        tokio::time::timeout(Duration::from_millis(800), &mut dial)
            .await
            .is_err()
    );
    assert_eq!(lan_started.load(Ordering::SeqCst), 0);
    let _ = gate_tx.send(());
    let (_ch, via) = dial.await.ok().expect("降级期健康中继应胜出");
    assert_eq!(via, ConnectionVia::Relay);
    assert_eq!(lan_started.load(Ordering::SeqCst), 0);
}

#[test]
fn is_same_live_target_tolerates_disk_sync_lan_subset_and_preserves_mode_change() {
    let existing = auto_cfg();
    let synced = vec![
        "ws://192.168.1.9:39771/ws".to_owned(),
        "ws://10.0.0.1:1/ws".to_owned(),
    ];
    let stale_disk = auto_cfg();
    assert!(crate::store::is_same_live_target(
        &existing,
        Some(&synced),
        &stale_disk
    ));
    let mut updated_disk = auto_cfg();
    updated_disk.lan_urls = vec!["ws://192.168.1.9:39771/ws".into()];
    assert!(crate::store::is_same_live_target(
        &existing,
        Some(&synced),
        &updated_disk
    ));
    let mut mode_changed = auto_cfg();
    mode_changed.network_mode = NetworkMode::RelayOnly;
    assert!(!crate::store::is_same_live_target(
        &existing,
        Some(&synced),
        &mode_changed
    ));
}
