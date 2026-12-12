//! 初次连接、配对和每次重连共用同一份候选列表。禁止的链路不进入拨号器。
use crate::{ConnectionVia, HubConfig, NetworkMode};
use mesh_transport::Endpoint;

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
