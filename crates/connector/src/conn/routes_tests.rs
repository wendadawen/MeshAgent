//! 路由候选构建、Happy Eyeballs 错峰竞速、零中继局域网发现与公钥失配优先级回归测试。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_transport::{Channel, Dialer, Endpoint, TransportError};
use tokio::time::Instant;

use crate::traits::{ConnectionVia, HubConfig, NetworkMode};

use super::{DialError, build_endpoints, dial_candidates_with_head_start, dial_route};

struct DummyChannel(String);

#[async_trait]
impl Channel for DummyChannel {
    async fn send(&self, _: Vec<u8>) -> Result<(), TransportError> {
        Ok(())
    }
    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(None)
    }
    async fn close(&self) -> Result<(), TransportError> {
        Ok(())
    }
    fn peer_label(&self) -> String {
        self.0.clone()
    }
}

enum Action {
    Pending,
    Ok(&'static str),
    KeyMismatch(&'static str),
    Err(&'static str),
}

struct StubDialer {
    lan: Action,
    relay: Action,
    relay_dials: Arc<AtomicUsize>,
}

#[async_trait]
impl Dialer for StubDialer {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
        let action = match endpoint {
            Endpoint::LanWs { .. } => &self.lan,
            Endpoint::WssRelay { .. } => {
                self.relay_dials.fetch_add(1, Ordering::Relaxed);
                &self.relay
            }
        };
        match action {
            Action::Pending => std::future::pending().await,
            Action::Ok(label) => Ok(Box::new(DummyChannel((*label).to_owned()))),
            Action::KeyMismatch(msg) => Err(TransportError::PublicKeyMismatch((*msg).into())),
            Action::Err(msg) => Err(TransportError::Connect((*msg).into())),
        }
    }
}

fn auto_cfg() -> HubConfig {
    HubConfig {
        hub_id: "hub".into(),
        name: "测试".into(),
        lan_urls: vec!["ws://10.0.0.2:39771/ws".into()],
        relay_url: Some("wss://relay.invalid".into()),
        hub_pub_key: Some("pin".into()),
        token: None,
        network_mode: NetworkMode::Auto,
    }
}

#[test]
fn manual_modes_never_dial_the_other_route_even_without_an_address() {
    use ConnectionVia::{Lan, Relay};
    let mut cfg = HubConfig {
        hub_id: "hub".into(),
        name: "测试".into(),
        lan_urls: vec!["ws://lan".into(), "ws://lan2".into()],
        relay_url: Some("wss://relay.invalid".into()),
        hub_pub_key: Some("pin".into()),
        token: None,
        network_mode: NetworkMode::Auto,
    };
    let via = |c: &HubConfig| {
        build_endpoints(c)
            .into_iter()
            .map(|(v, eps)| (v, eps.len()))
            .collect::<Vec<_>>()
    };
    assert_eq!(via(&cfg), [(Lan, 2), (Relay, 1)]);
    cfg.network_mode = NetworkMode::RelayOnly;
    assert_eq!(via(&cfg), [(Relay, 1)]);
    cfg.relay_url = None;
    assert!(via(&cfg).is_empty());
    cfg.network_mode = NetworkMode::LanOnly;
    cfg.relay_url = Some("wss://relay.invalid".into());
    assert_eq!(via(&cfg), [(Lan, 2)]);
    cfg.lan_urls.clear();
    assert!(via(&cfg).is_empty());
}

#[tokio::test(start_paused = true)]
async fn stalled_lan_races_relay_after_head_start_without_waiting_full_timeout() {
    let relay_dials = Arc::new(AtomicUsize::new(0));
    let dialer: Arc<dyn Dialer> = Arc::new(StubDialer {
        lan: Action::Pending,
        relay: Action::Ok("relay"),
        relay_dials: Arc::clone(&relay_dials),
    });
    let start = Instant::now();
    let (ch, via) = dial_candidates_with_head_start(
        &dialer,
        &auto_cfg(),
        Duration::from_secs(2),
        Duration::from_millis(40),
        false,
        None,
    )
    .await
    .ok()
    .expect("应经中继快速建连");
    assert_eq!(via, ConnectionVia::Relay);
    assert_eq!(ch.peer_label(), "relay");
    assert_eq!(relay_dials.load(Ordering::Relaxed), 1);
    assert!(start.elapsed() < Duration::from_millis(500));
}

#[tokio::test(start_paused = true)]
async fn fast_lan_wins_without_dialing_relay() {
    let relay_dials = Arc::new(AtomicUsize::new(0));
    let dialer: Arc<dyn Dialer> = Arc::new(StubDialer {
        lan: Action::Ok("lan"),
        relay: Action::Ok("relay"),
        relay_dials: Arc::clone(&relay_dials),
    });
    let (ch, via) = dial_candidates_with_head_start(
        &dialer,
        &auto_cfg(),
        Duration::from_secs(2),
        Duration::from_millis(200),
        false,
        None,
    )
    .await
    .ok()
    .expect("局域网应直连胜出");
    assert_eq!(via, ConnectionVia::Lan);
    assert_eq!(ch.peer_label(), "lan");
    assert_eq!(relay_dials.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn key_mismatch_precedence_preserved_during_happy_eyeballs() {
    let relay_dials = Arc::new(AtomicUsize::new(0));
    let lan_mismatch_relay_down: Arc<dyn Dialer> = Arc::new(StubDialer {
        lan: Action::KeyMismatch("旧内网 IP 公钥失配"),
        relay: Action::Err("中继瞬断"),
        relay_dials: Arc::clone(&relay_dials),
    });
    assert!(matches!(
        dial_candidates_with_head_start(
            &lan_mismatch_relay_down,
            &auto_cfg(),
            Duration::from_secs(1),
            Duration::from_millis(50),
            false,
            None,
        )
        .await,
        Err(DialError::Transient(_))
    ));

    let relay_mismatch: Arc<dyn Dialer> = Arc::new(StubDialer {
        lan: Action::Pending,
        relay: Action::KeyMismatch("中继公钥失配"),
        relay_dials: Arc::clone(&relay_dials),
    });
    assert!(matches!(
        dial_candidates_with_head_start(
            &relay_mismatch,
            &auto_cfg(),
            Duration::from_secs(2),
            Duration::from_millis(20),
            false,
            None,
        )
        .await,
        Err(DialError::KeyMismatch(_))
    ));
}

#[tokio::test]
async fn stale_lan_key_mismatch_does_not_mask_other_lan_transient_failure() {
    struct MultiLanDialer;
    #[async_trait]
    impl Dialer for MultiLanDialer {
        async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            match endpoint {
                Endpoint::LanWs { url, .. } if url.contains("192.168.1.2") => Err(
                    TransportError::PublicKeyMismatch("旧内网 IP 公钥失配".into()),
                ),
                _ => Err(TransportError::Connect("切网中暂不可达".into())),
            }
        }
    }
    let dialer: Arc<dyn Dialer> = Arc::new(MultiLanDialer);
    let config = HubConfig {
        hub_id: "hub-1".into(),
        name: "Hub".into(),
        lan_urls: vec![
            "ws://192.168.1.2:4132/ws".into(),
            "ws://192.168.1.3:4132/ws".into(),
        ],
        relay_url: None,
        hub_pub_key: Some("pk".into()),
        token: Some("tok".into()),
        network_mode: NetworkMode::LanOnly,
    };
    assert!(matches!(
        dial_candidates_with_head_start(
            &dialer,
            &config,
            Duration::from_secs(2),
            crate::conn::LAN_HEAD_START_DESKTOP,
            false,
            None
        )
        .await,
        Err(DialError::Transient(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn zero_relay_udp_discovery_connects_fresh_lan_ip_with_pinned_key() {
    struct DiscoveryDialer {
        relay_dials: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl Dialer for DiscoveryDialer {
        async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            match endpoint {
                Endpoint::LanWs {
                    url,
                    expected_pub_key,
                } if url == "ws://192.168.145.43:39771/ws" => {
                    assert_eq!(expected_pub_key.as_deref(), Some("pin"));
                    Ok(Box::new(DummyChannel(url.clone())))
                }
                Endpoint::LanWs { .. } => Err(TransportError::Connect("旧内网 IP 不可达".into())),
                Endpoint::WssRelay { .. } => {
                    self.relay_dials.fetch_add(1, Ordering::Relaxed);
                    Err(TransportError::Connect("中继不可达".into()))
                }
            }
        }

        async fn discover_lan_urls(&self, node_id: &str, _timeout: Duration) -> Vec<String> {
            assert_eq!(node_id, "hub");
            tokio::task::yield_now().await;
            vec![
                "ws://127.0.0.1:39771/ws".into(),
                "ws://192.168.145.43:39771/ws".into(),
            ]
        }
    }

    let relay_dials = Arc::new(AtomicUsize::new(0));
    let dialer: Arc<dyn Dialer> = Arc::new(DiscoveryDialer {
        relay_dials: Arc::clone(&relay_dials),
    });
    let (ch, via) = dial_candidates_with_head_start(
        &dialer,
        &auto_cfg(),
        Duration::from_secs(2),
        crate::conn::LAN_HEAD_START_DESKTOP,
        false,
        None,
    )
    .await
    .ok()
    .expect("零中继局域网发现应直接连上新内网 IP");
    assert_eq!(via, ConnectionVia::Lan);
    assert_eq!(ch.peer_label(), "ws://192.168.145.43:39771/ws");
    assert_eq!(
        relay_dials.load(Ordering::Relaxed),
        0,
        "局域网发现快速胜出时不应误拨中继"
    );

    let mut legacy = auto_cfg();
    legacy.lan_urls = vec!["ws://127.0.0.1:1/ws".into()];
    let (lan, _) = dial_route(
        &dialer,
        &legacy,
        ConnectionVia::Lan,
        Duration::from_secs(2),
        None,
    )
    .await
    .ok()
    .expect("仅存回环地址也应能重新发现局域网");
    let merged =
        crate::store::merge_synced_lan_urls(&legacy.lan_urls, &[lan.peer_label()]).unwrap();
    assert!(merged.contains(&lan.peer_label()));
    assert!(merged.contains(&legacy.lan_urls[0]));

    // Relay -> LAN 探优即使历史 lan_urls 为空也能靠 UDP 发现直连。
    let mut relay_only_hist = auto_cfg();
    relay_only_hist.lan_urls.clear();
    let (ch2, via2) = dial_route(
        &dialer,
        &relay_only_hist,
        ConnectionVia::Lan,
        Duration::from_secs(2),
        None,
    )
    .await
    .ok()
    .expect("中继回切探优应通过 UDP 发现直连新内网 IP");
    assert_eq!(via2, ConnectionVia::Lan);
    assert_eq!(ch2.peer_label(), "ws://192.168.145.43:39771/ws");
}
