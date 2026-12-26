//! 初次连接、配对和每次重连共用同一份候选构建与 Happy Eyeballs 错峰竞速拨号逻辑。禁止的链路不进入拨号器。

use std::sync::Arc;
use std::time::Duration;

use mesh_transport::{Channel, Dialer, Endpoint, TransportError};
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

use crate::traits::{ConnectionVia, HubConfig, NetworkMode};

use super::until_cancelled;

/// 自动模式下给局域网直连的优先窗口：同网段通常在 10–50ms 内完成握手，不触发中继拨号；
/// 离开局域网（5G/访客 Wi-Fi）时仅等待 300ms 即并发起拨中继，消除原先 2s 串行空等。
const LAN_HEAD_START: Duration = Duration::from_millis(300);

pub(super) enum DialError {
    NoEndpoints,
    Cancelled,
    KeyMismatch(String),
    Timeout(String),
    Transient(String),
}

pub(super) fn build_lan_endpoints(cfg: &HubConfig) -> Vec<Endpoint> {
    if cfg.network_mode == NetworkMode::RelayOnly {
        return Vec::new();
    }
    cfg.lan_urls
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|url| Endpoint::LanWs {
            url: url.to_owned(),
            expected_pub_key: cfg.hub_pub_key.clone(),
        })
        .collect()
}

pub(super) fn build_endpoints(cfg: &HubConfig) -> Vec<(ConnectionVia, Vec<Endpoint>)> {
    let mut groups = Vec::new();
    let lan = build_lan_endpoints(cfg);
    if !lan.is_empty() {
        groups.push((ConnectionVia::Lan, lan));
    }
    if cfg.network_mode != NetworkMode::LanOnly
        && let Some(url) = cfg
            .relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        groups.push((
            ConnectionVia::Relay,
            vec![Endpoint::WssRelay {
                relay_url: url.to_owned(),
                node_id: cfg.hub_id.clone(),
                expected_pub_key: cfg.hub_pub_key.clone(),
            }],
        ));
    }
    groups
}

/// 仅并发探测局域网直连候选（供稳态「中继 → 局域网」后台探优使用，绝不拨中继）。
pub(super) async fn dial_lan_candidates(
    dialer: &Arc<dyn Dialer>,
    config: &HubConfig,
    timeout: Duration,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<(Box<dyn Channel>, ConnectionVia), DialError> {
    if config.network_mode != NetworkMode::Auto {
        return Err(DialError::NoEndpoints);
    }
    dial_groups(
        dialer,
        build_lan_endpoints(config),
        Vec::new(),
        timeout,
        timeout,
        false,
        cancel_rx,
    )
    .await
}

/// 仅拨号中继候选（供配对路径在局域网握手黑洞后回退健康中继）。
pub(super) async fn dial_relay_candidates(
    dialer: &Arc<dyn Dialer>,
    config: &HubConfig,
    timeout: Duration,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<(Box<dyn Channel>, ConnectionVia), DialError> {
    let relay_endpoints = build_endpoints(config)
        .into_iter()
        .find_map(|(via, eps)| (via == ConnectionVia::Relay).then_some(eps))
        .unwrap_or_default();
    dial_groups(
        dialer,
        Vec::new(),
        relay_endpoints,
        timeout,
        timeout,
        false,
        cancel_rx,
    )
    .await
}

/// 按链路类型错峰并发竞速拨号（配对兑换与常驻连接共用），区分中继/局域网公钥失配与瞬态断网。
pub(super) async fn dial_candidates(
    dialer: &Arc<dyn Dialer>,
    config: &HubConfig,
    handshake_timeout: Duration,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<(Box<dyn Channel>, ConnectionVia), DialError> {
    dial_candidates_ordered(dialer, config, handshake_timeout, false, cancel_rx).await
}

/// 支持在局域网降级冷却期内中继优先拨号，避免坏局域网反复掐断健康中继。
pub(super) async fn dial_candidates_ordered(
    dialer: &Arc<dyn Dialer>,
    config: &HubConfig,
    handshake_timeout: Duration,
    prefer_relay: bool,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<(Box<dyn Channel>, ConnectionVia), DialError> {
    dial_candidates_with_head_start(
        dialer,
        config,
        handshake_timeout,
        LAN_HEAD_START,
        prefer_relay,
        cancel_rx,
    )
    .await
}

async fn dial_candidates_with_head_start(
    dialer: &Arc<dyn Dialer>,
    config: &HubConfig,
    handshake_timeout: Duration,
    head_start: Duration,
    prefer_relay: bool,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<(Box<dyn Channel>, ConnectionVia), DialError> {
    let mut lan_endpoints = Vec::new();
    let mut relay_endpoints = Vec::new();
    for (via, endpoints) in build_endpoints(config) {
        match via {
            ConnectionVia::Lan => lan_endpoints = endpoints,
            ConnectionVia::Relay => relay_endpoints = endpoints,
        }
    }
    dial_groups(
        dialer,
        lan_endpoints,
        relay_endpoints,
        handshake_timeout,
        head_start,
        prefer_relay,
        cancel_rx,
    )
    .await
}

async fn dial_groups(
    dialer: &Arc<dyn Dialer>,
    mut lan_endpoints: Vec<Endpoint>,
    mut relay_endpoints: Vec<Endpoint>,
    handshake_timeout: Duration,
    head_start: Duration,
    prefer_relay: bool,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<(Box<dyn Channel>, ConnectionVia), DialError> {
    if lan_endpoints.is_empty() && relay_endpoints.is_empty() {
        return Err(DialError::NoEndpoints);
    }
    let has_lan = !lan_endpoints.is_empty();
    let has_relay = !relay_endpoints.is_empty();
    let overall_deadline = Instant::now() + handshake_timeout;
    let head_start_deadline = overall_deadline.min(Instant::now() + head_start);

    let spawn_batch = |tasks: &mut tokio::task::JoinSet<_>, endpoints: &mut Vec<Endpoint>| {
        for endpoint in endpoints.drain(..) {
            let dialer = Arc::clone(dialer);
            tasks.spawn(async move { dialer.connect(&endpoint).await });
        }
    };
    let mut lan_tasks = tokio::task::JoinSet::new();
    let mut relay_tasks = tokio::task::JoinSet::new();
    let mut lan_started = !has_lan;
    let mut relay_started = !has_relay;
    if prefer_relay && has_relay {
        spawn_batch(&mut relay_tasks, &mut relay_endpoints);
        relay_started = true;
    } else if has_lan {
        spawn_batch(&mut lan_tasks, &mut lan_endpoints);
        lan_started = true;
    } else {
        spawn_batch(&mut relay_tasks, &mut relay_endpoints);
        relay_started = true;
    }

    let mut cancel_owned = cancel_rx.cloned();
    let mut last_error = String::from("建立通道超时");
    let mut lan_key_rejected: Option<String> = None;
    let mut relay_key_rejected: Option<String> = None;
    let mut lan_transient_failed = false;
    let mut relay_transient_failed = false;
    let mut timed_out = false;

    loop {
        if lan_started && relay_started && lan_tasks.is_empty() && relay_tasks.is_empty() {
            break;
        }
        let secondary_pending = !lan_started || !relay_started;
        let wait_cancel = async {
            match cancel_owned.as_mut() {
                Some(rx) => until_cancelled(rx).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            _ = wait_cancel => {
                lan_tasks.abort_all();
                relay_tasks.abort_all();
                return Err(DialError::Cancelled);
            }
            _ = sleep_until(overall_deadline) => {
                timed_out = true;
                if has_lan && (!lan_started || !lan_tasks.is_empty()) {
                    lan_transient_failed = true;
                }
                if has_relay && (!relay_started || !relay_tasks.is_empty()) {
                    relay_transient_failed = true;
                }
                lan_tasks.abort_all();
                relay_tasks.abort_all();
                break;
            }
            Some(joined) = lan_tasks.join_next(), if !lan_tasks.is_empty() => {
                match joined {
                    Ok(Ok(channel)) => {
                        lan_tasks.abort_all();
                        relay_tasks.abort_all();
                        return Ok((channel, ConnectionVia::Lan));
                    }
                    Ok(Err(TransportError::PublicKeyMismatch(detail))) => {
                        lan_key_rejected = Some(detail.clone());
                        last_error = detail;
                    }
                    Ok(Err(err)) => {
                        lan_transient_failed = true;
                        last_error = err.to_string();
                    }
                    Err(_) => {
                        lan_transient_failed = true;
                    }
                }
                if lan_tasks.is_empty() && !relay_started {
                    spawn_batch(&mut relay_tasks, &mut relay_endpoints);
                    relay_started = true;
                }
            }
            Some(joined) = relay_tasks.join_next(), if !relay_tasks.is_empty() => {
                match joined {
                    Ok(Ok(channel)) => {
                        lan_tasks.abort_all();
                        relay_tasks.abort_all();
                        return Ok((channel, ConnectionVia::Relay));
                    }
                    Ok(Err(TransportError::PublicKeyMismatch(detail))) => {
                        // 记录中继公钥失配但不立即中止在途局域网拨号，允许健康局域网继续胜出。
                        relay_key_rejected = Some(detail.clone());
                        last_error = detail;
                    }
                    Ok(Err(err)) => {
                        relay_transient_failed = true;
                        last_error = err.to_string();
                    }
                    Err(_) => {
                        relay_transient_failed = true;
                    }
                }
                if relay_tasks.is_empty() && !lan_started {
                    spawn_batch(&mut lan_tasks, &mut lan_endpoints);
                    lan_started = true;
                }
            }
            _ = sleep_until(head_start_deadline), if secondary_pending => {
                if !relay_started {
                    spawn_batch(&mut relay_tasks, &mut relay_endpoints);
                    relay_started = true;
                }
                if !lan_started {
                    spawn_batch(&mut lan_tasks, &mut lan_endpoints);
                    lan_started = true;
                }
            }
        }
    }

    if let Some(detail) = relay_key_rejected {
        return Err(DialError::KeyMismatch(detail));
    }
    // 仅当其余局域网候选与中继均未遭遇瞬态失败、仅剩明确公钥失配时，才终止重连。
    if !relay_transient_failed
        && !lan_transient_failed
        && let Some(detail) = lan_key_rejected
    {
        return Err(DialError::KeyMismatch(detail));
    }
    if timed_out {
        return Err(DialError::Timeout(last_error));
    }
    Err(DialError::Transient(last_error))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;

    use super::*;

    struct DummyChannel(&'static str);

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
            self.0.to_owned()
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
                Action::Ok(label) => Ok(Box::new(DummyChannel(label))),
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
            async fn connect(
                &self,
                endpoint: &Endpoint,
            ) -> Result<Box<dyn Channel>, TransportError> {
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
            dial_candidates(&dialer, &config, Duration::from_secs(2), None).await,
            Err(DialError::Transient(_))
        ));
    }
}
