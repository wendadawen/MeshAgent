//! 初次连接、配对和每次重连共用同一份候选构建与分组竞速拨号逻辑。禁止的链路不进入拨号器。

use std::sync::Arc;
use std::time::Duration;

use mesh_transport::{Channel, Dialer, Endpoint, TransportError};
use tokio::sync::watch;

use crate::{ConnectionVia, HubConfig, NetworkMode};

use super::until_cancelled;

/// 存在中继回退时单条局域网地址的快速探测上限，避免离开局域网后被 TCP SYN 超时拖慢。
const LAN_FALLBACK_PROBE: Duration = Duration::from_secs(2);

pub(super) enum DialError {
    NoEndpoints,
    Cancelled,
    KeyMismatch(String),
    Transient(String),
}

enum RaceError {
    Cancelled,
    KeyMismatch(String),
    Transient(String),
}

pub(super) fn build_endpoints(cfg: &HubConfig) -> Vec<(ConnectionVia, Endpoint)> {
    let mut endpoints = Vec::new();
    if cfg.network_mode != NetworkMode::RelayOnly {
        for url in cfg
            .lan_urls
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            endpoints.push((
                ConnectionVia::Lan,
                Endpoint::LanWs {
                    url: url.to_owned(),
                    expected_pub_key: cfg.hub_pub_key.clone(),
                },
            ));
        }
    }
    if cfg.network_mode != NetworkMode::LanOnly
        && let Some(url) = cfg
            .relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        endpoints.push((
            ConnectionVia::Relay,
            Endpoint::WssRelay {
                relay_url: url.to_owned(),
                node_id: cfg.hub_id.clone(),
                expected_pub_key: cfg.hub_pub_key.clone(),
            },
        ));
    }
    endpoints
}

/// 按链路类型分组并同组并发竞速拨号（配对兑换与常驻连接共用），区分中继/局域网公钥失配与瞬态断网。
pub(super) async fn dial_candidates(
    dialer: &Arc<dyn Dialer>,
    config: &HubConfig,
    handshake_timeout: Duration,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<(Box<dyn Channel>, ConnectionVia), DialError> {
    let candidates = build_endpoints(config);
    if candidates.is_empty() {
        return Err(DialError::NoEndpoints);
    }
    let mut groups: Vec<(ConnectionVia, Vec<Endpoint>)> = Vec::new();
    for (via, endpoint) in candidates {
        if let Some((last_via, list)) = groups.last_mut()
            && *last_via == via
        {
            list.push(endpoint);
        } else {
            groups.push((via, vec![endpoint]));
        }
    }
    let total = groups.len();
    let mut last_error = String::from("建立通道超时");
    let mut relay_key_rejected: Option<String> = None;
    let mut lan_key_rejected: Option<String> = None;
    let mut relay_transient_failed = false;

    for (idx, (via, endpoints)) in groups.into_iter().enumerate() {
        let has_more = idx + 1 < total;
        let dial_limit = if matches!(via, ConnectionVia::Lan) && has_more {
            handshake_timeout.min(LAN_FALLBACK_PROBE)
        } else {
            handshake_timeout
        };
        match race_endpoints(dialer, endpoints, dial_limit, cancel_rx).await {
            Ok(channel) => return Ok((channel, via)),
            Err(RaceError::Cancelled) => return Err(DialError::Cancelled),
            Err(RaceError::KeyMismatch(detail)) => {
                match via {
                    ConnectionVia::Relay => relay_key_rejected = Some(detail.clone()),
                    ConnectionVia::Lan => lan_key_rejected = Some(detail.clone()),
                }
                last_error = detail;
            }
            Err(RaceError::Transient(msg)) => {
                if matches!(via, ConnectionVia::Relay) {
                    relay_transient_failed = true;
                }
                last_error = msg;
            }
        }
    }
    // 中继按 hub_id 精准路由，公钥失配必为中间人或 Hub 重置；
    // 若仅局域网旧 IP 遇公钥失配且中继遭遇临时抖动，则返回瞬态错误以继续等待中继恢复。
    if let Some(detail) = relay_key_rejected {
        return Err(DialError::KeyMismatch(detail));
    }
    if !relay_transient_failed && let Some(detail) = lan_key_rejected {
        return Err(DialError::KeyMismatch(detail));
    }
    Err(DialError::Transient(last_error))
}

async fn race_endpoints(
    dialer: &Arc<dyn Dialer>,
    endpoints: Vec<Endpoint>,
    dial_limit: Duration,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<Box<dyn Channel>, RaceError> {
    let mut tasks = tokio::task::JoinSet::new();
    for endpoint in endpoints {
        let dialer = Arc::clone(dialer);
        tasks.spawn(async move { dialer.connect(&endpoint).await });
    }
    let deadline = tokio::time::sleep(dial_limit);
    tokio::pin!(deadline);
    let mut cancel_owned = cancel_rx.cloned();
    let mut key_err: Option<String> = None;
    let mut last_err = String::from("建立通道超时");

    loop {
        let wait_cancel = async {
            match cancel_owned.as_mut() {
                Some(rx) => until_cancelled(rx).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            _ = wait_cancel => {
                tasks.abort_all();
                return Err(RaceError::Cancelled);
            }
            _ = &mut deadline => {
                tasks.abort_all();
                break;
            }
            next = tasks.join_next() => {
                let Some(joined) = next else { break; };
                match joined {
                    Ok(Ok(channel)) => {
                        tasks.abort_all();
                        return Ok(channel);
                    }
                    Ok(Err(TransportError::PublicKeyMismatch(detail))) => {
                        key_err = Some(detail.clone());
                        last_err = detail;
                    }
                    Ok(Err(err)) => {
                        last_err = err.to_string();
                    }
                    Err(_) => {}
                }
            }
        }
    }
    match key_err {
        Some(detail) => Err(RaceError::KeyMismatch(detail)),
        None => Err(RaceError::Transient(last_err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
                .map(|(v, _)| v)
                .collect::<Vec<_>>()
        };
        assert_eq!(via(&cfg), [Lan, Lan, Relay]);
        cfg.network_mode = NetworkMode::RelayOnly;
        assert_eq!(via(&cfg), [Relay]);
        cfg.relay_url = None;
        assert!(via(&cfg).is_empty());
        cfg.network_mode = NetworkMode::LanOnly;
        cfg.relay_url = Some("wss://relay.invalid".into());
        assert_eq!(via(&cfg), [Lan, Lan]);
        cfg.lan_urls.clear();
        assert!(via(&cfg).is_empty());
    }
}
