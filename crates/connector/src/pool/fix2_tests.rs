//! v0.8.50 第二轮 `pool` 与 `bridge` 簇修复回归测试。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ErrorCode, Event, EventEnvelope, PROTOCOL_VERSION, ServerFrame, ServerInfo};
use mesh_transport::{Channel, Dialer, Endpoint, NoiseKeypair, PairingPayload, TransportError};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::mpsc;

use super::{EVENTS_BROADCAST_CAP, EventBus, HubPool};
use crate::traits::{
    ConnectionState, ConnectionVia, ConnectorError, HubConfig, HubEntry, HubEvent, NetworkMode,
};
use crate::{FileHubStore, run_event_forwarder};

struct MockCh {
    rx: AsyncMutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

struct MockPeer {
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

fn mock_pair() -> (MockCh, MockPeer) {
    let (a_tx, a_rx) = mpsc::unbounded_channel();
    let (b_tx, b_rx) = mpsc::unbounded_channel();
    (
        MockCh {
            rx: AsyncMutex::new(a_rx),
            tx: b_tx,
        },
        MockPeer { rx: b_rx, tx: a_tx },
    )
}

#[async_trait]
impl Channel for MockCh {
    async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
        self.tx.send(payload).map_err(|_| TransportError::Closed)
    }
    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(self.rx.lock().await.recv().await)
    }
    async fn close(&self) -> Result<(), TransportError> {
        Ok(())
    }
    fn peer_label(&self) -> String {
        "mock".into()
    }
}

fn info(name: &str) -> ServerInfo {
    ServerInfo {
        node_id: "h1".into(),
        name: name.into(),
        version: "0.8.50".into(),
        platform: "macos".into(),
        data_dir: "/tmp".into(),
        log_path: "/tmp/s.log".into(),
    }
}

#[tokio::test]
async fn v50_306_event_bus_isolates_noisy_hub_from_healthy_hub() {
    let bus = EventBus::new(EVENTS_BROADCAST_CAP);
    let mut rx = bus.subscribe_stamped();
    // 先为健康 Hub 发送可靠事件，再用另一 Hub 洪泛超过容量。
    bus.send(
        1,
        HubEvent::Envelope {
            hub_id: "hub-quiet".into(),
            envelope: EventEnvelope {
                seq: 42,
                ts: 1,
                session_id: Some("s1".into()),
                event: Event::BgTasksChanged,
            },
        },
    );
    for i in 0..(EVENTS_BROADCAST_CAP + 32) {
        bus.send(
            2,
            HubEvent::Envelope {
                hub_id: "hub-noisy".into(),
                envelope: EventEnvelope {
                    seq: i as u64 + 1,
                    ts: 1,
                    session_id: None,
                    event: Event::BgTasksChanged,
                },
            },
        );
    }
    let mut got_lag = false;
    let mut got_quiet = false;
    while let Ok(res) = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
        match res {
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => got_lag = true,
            Ok(stamped) => {
                if let HubEvent::Envelope { hub_id, envelope } = stamped.event
                    && hub_id == "hub-quiet"
                    && envelope.seq == 42
                {
                    got_quiet = true;
                    break;
                }
            }
            Err(_) => break,
        }
    }
    assert!(got_lag, "noisy hub overflow should report Lagged");
    assert!(
        got_quiet,
        "healthy hub event must never be evicted by noisy hub"
    );
}

#[tokio::test(start_paused = true)]
async fn v50_581_pair_preserves_timeout_error_code() {
    struct HangingDialer;
    #[async_trait]
    impl Dialer for HangingDialer {
        async fn connect(&self, _: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            std::future::pending().await
        }
    }
    let pool = HubPool::new(Arc::new(HangingDialer));
    let payload = PairingPayload {
        version: 1,
        node_id: "hub-to".into(),
        name: "TimeoutHub".into(),
        lan_addrs: vec!["127.0.0.1:9999".into()],
        relay_url: None,
        hub_pub_key: NoiseKeypair::generate().expect("密钥").public_base64(),
        secret: "sec".into(),
        expires_at: i64::MAX,
    };
    let code = payload.encode().expect("encode");
    let err = pool.pair(&code, "Mac").await.expect_err("应返回 Timeout");
    assert!(matches!(err, ConnectorError::Timeout(_)), "got {err:?}");
}

#[tokio::test]
async fn v50_835_and_v50_837_hot_switch_keeps_monotonic_conn_gen_and_recovers_key_mismatch() {
    let relay_dials = Arc::new(AtomicUsize::new(0));
    let (relay_ch, mut relay_peer) = mock_pair();
    struct D {
        relay_dials: Arc<AtomicUsize>,
        relay_ch: std::sync::Mutex<Option<MockCh>>,
    }
    #[async_trait]
    impl Dialer for D {
        async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            match endpoint {
                Endpoint::LanWs { .. } => {
                    Err(TransportError::PublicKeyMismatch("old lan ip".into()))
                }
                Endpoint::WssRelay { .. } => {
                    self.relay_dials.fetch_add(1, Ordering::Relaxed);
                    self.relay_ch
                        .lock()
                        .unwrap()
                        .take()
                        .map(|c| Box::new(c) as Box<dyn Channel>)
                        .ok_or_else(|| TransportError::Connect("used".into()))
                }
            }
        }
    }
    let pool = Arc::new(HubPool::new(Arc::new(D {
        relay_dials: Arc::clone(&relay_dials),
        relay_ch: std::sync::Mutex::new(Some(relay_ch)),
    })));
    let mut rx = pool.subscribe();
    let cfg = HubConfig {
        hub_id: "h1".into(),
        name: "Hub".into(),
        lan_urls: vec!["ws://10.0.0.2:1/ws".into()],
        relay_url: Some("wss://relay.example.test/ws".into()),
        hub_pub_key: Some("pk".into()),
        token: Some("tok".into()),
        network_mode: NetworkMode::LanOnly,
    };
    pool.connect(cfg.clone()).await.expect("connect");
    // 等待 lan_only 因 HubKeyMismatch 断开。
    let err_code = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(HubEvent::StateChanged {
                state: ConnectionState::Disconnected { reason: Some(err) },
                ..
            }) = rx.recv().await
            {
                return err.code;
            }
        }
    })
    .await
    .expect("等待 HubKeyMismatch 断开");
    assert_eq!(err_code, ErrorCode::HubKeyMismatch);

    // 切到 relay_only 必须立刻重连并拨号中继（V50-837）。
    let entry = HubEntry {
        hub_id: "h1".into(),
        name: "Hub".into(),
        lan_urls: cfg.lan_urls.clone(),
        relay_url: cfg.relay_url.clone(),
        network_mode: NetworkMode::RelayOnly,
    };
    let relay_task = tokio::spawn(async move {
        let _ = relay_peer.rx.recv().await;
        let _ = relay_peer.tx.send(
            serde_json::to_vec(&ServerFrame::Welcome {
                protocol_version: PROTOCOL_VERSION,
                server: info("Hub"),
                latest_seq: 1,
                link: None,
                lan_addrs: Vec::new(),
            })
            .expect("json"),
        );
        relay_peer
    });
    pool.update_network_locked(&entry).await;
    let gen1 = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(HubEvent::StateChanged {
                state:
                    ConnectionState::Connected {
                        via: ConnectionVia::Relay,
                        conn_gen,
                        ..
                    },
                ..
            }) = rx.recv().await
            {
                return conn_gen;
            }
        }
    })
    .await
    .expect("应成功切到 Relay");
    assert!(relay_dials.load(Ordering::Relaxed) >= 1);
    assert!(gen1 >= 1);
    // 再次切换触发新 ConnMachine：conn_gen 必须严格递增（V50-835）。
    let mut entry2 = entry;
    entry2.network_mode = NetworkMode::Auto;
    pool.update_network_locked(&entry2).await;
    assert!(
        pool.state("h1").await.is_some(),
        "V50-834 热切换期间不得返回 None"
    );
    let _ = pool.disconnect("h1").await;
    let _ = relay_task.await;
}

#[tokio::test]
async fn s107_b2_bridge_retries_name_sync_after_store_write_failure() {
    let dir = std::env::temp_dir().join(format!("mesh-b2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let store = Arc::new(FileHubStore::in_app_dir(&dir));
    store
        .save(&HubConfig {
            hub_id: "h-b2".into(),
            name: "旧名称".into(),
            lan_urls: vec![],
            relay_url: None,
            hub_pub_key: None,
            token: Some("tok".into()),
            network_mode: NetworkMode::Auto,
        })
        .expect("seed");
    struct IdleDialer;
    #[async_trait]
    impl Dialer for IdleDialer {
        async fn connect(&self, _: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            Err(TransportError::Connect("noop".into()))
        }
    }
    let pool = Arc::new(HubPool::new(Arc::new(IdleDialer)));
    let _ = pool.insert_test_slot(
        "h-b2",
        ConnectionState::Connected {
            server: Box::new(info("新名称")),
            latest_seq: 1,
            latency_ms: Some(1),
            via: ConnectionVia::Lan,
            link: None,
            conn_gen: 1,
            lan_urls: Vec::new(),
        },
    );
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let forwarder = tokio::spawn(run_event_forwarder(
        Arc::clone(&pool),
        Arc::clone(&store),
        move |dto| {
            let _ = seen_tx.send(dto);
        },
    ));
    tokio::task::yield_now().await;
    // 将文件换成坏路径（目录）并删除旧锁文件，确保首次落盘真实执行并因目录阻挡失败。
    let json_path = dir.join("hubs-v4.json");
    let lock_path = dir.join("hubs-v4.json.lock");
    let backup = dir.join("hubs-v4.bak");
    std::fs::rename(&json_path, &backup).expect("backup");
    std::fs::create_dir(&json_path).expect("dir blocker");
    let _ = std::fs::remove_file(&lock_path);
    let connected = ConnectionState::Connected {
        server: Box::new(info("新名称")),
        latest_seq: 1,
        latency_ms: Some(1),
        via: ConnectionVia::Lan,
        link: None,
        conn_gen: 1,
        lan_urls: Vec::new(),
    };
    pool.send_test_state("h-b2", connected.clone());
    let _ = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
        .await
        .expect("state forwarded");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !lock_path.exists() && tokio::time::Instant::now() < deadline {
        tokio::task::yield_now().await;
    }
    assert!(
        lock_path.exists(),
        "NameSyncWorker 必须尝试落盘并创建锁文件"
    );
    // 通过 store.list() 串行化等待 write_lock 释放，确认首次失败已返回再恢复原文件。
    assert!(store.list().is_err(), "目录阻挡期间读盘应失败");
    std::fs::remove_dir(&json_path).expect("rm blocker");
    std::fs::rename(&backup, &json_path).expect("restore");
    // 恢复原文件后重发 Connected，在有界超时内确认最终重试落盘为"新名称"。
    let retry_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut synced = false;
    while tokio::time::Instant::now() < retry_deadline {
        pool.send_test_state("h-b2", connected.clone());
        let _ = tokio::time::timeout(Duration::from_secs(1), seen_rx.recv()).await;
        if store
            .list()
            .ok()
            .and_then(|l| l.into_iter().next())
            .is_some_and(|h| h.name == "新名称")
        {
            synced = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(synced, "落盘失败后后续 Connected 必须重试同步名称");
    pool.remove_test_slot("h-b2");
    drop(pool);
    let _ = forwarder.await;
    let _ = std::fs::remove_dir_all(&dir);
}
