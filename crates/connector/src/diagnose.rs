//! 端到端网络诊断：并发探测同网段 UDP 发现、候选局域网直连与 WSS 中继连通性，输出通俗结论。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use mesh_transport::{
    Dialer, Endpoint, TransportError, is_loopback_lan_url, normalize_remote_lan_ws_url,
};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};

use crate::pool::HubPool;
use crate::traits::{ConnectionState, ConnectionVia, HubConfig, NetworkMode};

const DIAG_UDP_TIMEOUT: Duration = Duration::from_millis(500);
const DIAG_LAN_TIMEOUT: Duration = Duration::from_secs(2);
const DIAG_RELAY_TIMEOUT: Duration = Duration::from_secs(3);
const DIAG_CLOSE_TIMEOUT: Duration = Duration::from_millis(300);
const MAX_DIAG_LAN_PROBES: usize = 6;

/// 单条候选路由的连通性诊断状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteProbeStatus {
    Ok,
    Timeout,
    Refused,
    Unreachable,
    KeyMismatch,
    Failed,
}

/// 单条候选路由的探测结果（仅包含脱敏目标与通俗原因，绝不泄露中继 token）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteProbeResult {
    pub via: ConnectionVia,
    pub target: String,
    pub status: RouteProbeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// 单个 Hub 的完整网络诊断报告（零副作用，不影响当前在线会话）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkDiagnostics {
    pub hub_id: String,
    pub network_mode: NetworkMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_via: Option<ConnectionVia>,
    pub udp_discovered: Vec<String>,
    pub routes: Vec<RouteProbeResult>,
    pub summary: String,
}

/// 合并连接池实时同步的局域网地址与当前链路态后执行并发诊断。
pub(crate) async fn diagnose_hub_with_pool(
    pool: &HubPool,
    mut config: HubConfig,
) -> NetworkDiagnostics {
    if let Some(live_lan) = pool.latest_hub_lan_urls(&config.hub_id)
        && let Some(merged) = crate::store::merge_synced_lan_urls(&config.lan_urls, &live_lan)
    {
        config.lan_urls = merged;
    }
    let active_via = match pool.state(&config.hub_id).await {
        Some(ConnectionState::Connected { via, .. }) => Some(via),
        _ => None,
    };
    diagnose_hub(pool.dialer(), &config, active_via).await
}

/// 并发探测局域网 UDP 发现、候选直连地址与中继路由，生成通俗中文排障结论。
pub async fn diagnose_hub(
    dialer: Arc<dyn Dialer>,
    config: &HubConfig,
    active_via: Option<ConnectionVia>,
) -> NetworkDiagnostics {
    let loopback_only =
        !config.lan_urls.is_empty() && config.lan_urls.iter().all(|u| is_loopback_lan_url(u));
    let can_discover = config.network_mode != NetworkMode::RelayOnly
        && !config.hub_id.trim().is_empty()
        && !loopback_only;

    let udp_discovered: Vec<String> = if can_discover {
        let mut urls = Vec::new();
        for raw in dialer
            .discover_lan_urls(&config.hub_id, DIAG_UDP_TIMEOUT)
            .await
        {
            if let Some(norm) = normalize_remote_lan_ws_url(&raw)
                && !urls.contains(&norm)
            {
                urls.push(norm);
            }
        }
        urls
    } else {
        Vec::new()
    };

    let mut lan_targets = Vec::new();
    let mut seen = HashSet::new();
    for raw in udp_discovered.iter().chain(config.lan_urls.iter()) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = normalize_remote_lan_ws_url(trimmed).unwrap_or_else(|| trimmed.to_owned());
        if seen.insert(key.clone()) {
            lan_targets.push(key);
            if lan_targets.len() >= MAX_DIAG_LAN_PROBES {
                break;
            }
        }
    }

    let mut tasks = JoinSet::new();
    for (idx, url) in lan_targets.into_iter().enumerate() {
        let dialer = Arc::clone(&dialer);
        let pub_key = config.hub_pub_key.clone();
        tasks.spawn(async move {
            let res = probe_endpoint(
                dialer,
                ConnectionVia::Lan,
                display_target(&url),
                Endpoint::LanWs {
                    url,
                    expected_pub_key: pub_key,
                },
                DIAG_LAN_TIMEOUT,
            )
            .await;
            (idx, res)
        });
    }

    if let Some(relay_url) = config
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let relay_url = relay_url.to_owned();
        let display = display_target(&relay_url);
        let dialer = Arc::clone(&dialer);
        let node_id = config.hub_id.clone();
        let pub_key = config.hub_pub_key.clone();
        tasks.spawn(async move {
            let res = probe_endpoint(
                dialer,
                ConnectionVia::Relay,
                display,
                Endpoint::WssRelay {
                    relay_url,
                    node_id,
                    expected_pub_key: pub_key,
                },
                DIAG_RELAY_TIMEOUT,
            )
            .await;
            (usize::MAX, res)
        });
    }

    let mut indexed = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        if let Ok(item) = joined {
            indexed.push(item);
        }
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    let routes: Vec<RouteProbeResult> = indexed.into_iter().map(|(_, r)| r).collect();
    let summary = summarize(config.network_mode, active_via, &udp_discovered, &routes);

    NetworkDiagnostics {
        hub_id: config.hub_id.clone(),
        network_mode: config.network_mode,
        active_via,
        udp_discovered: udp_discovered.iter().map(|u| display_target(u)).collect(),
        routes,
        summary,
    }
}

async fn probe_endpoint(
    dialer: Arc<dyn Dialer>,
    via: ConnectionVia,
    target: String,
    endpoint: Endpoint,
    limit: Duration,
) -> RouteProbeResult {
    let start = Instant::now();
    match timeout(limit, dialer.connect(&endpoint)).await {
        Ok(Ok(channel)) => {
            let ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            let _ = timeout(DIAG_CLOSE_TIMEOUT, channel.close()).await;
            RouteProbeResult {
                via,
                target,
                status: RouteProbeStatus::Ok,
                latency_ms: Some(ms),
                detail: None,
            }
        }
        Ok(Err(err)) => {
            let (status, detail) = classify_probe_error(via, &err);
            RouteProbeResult {
                via,
                target,
                status,
                latency_ms: None,
                detail: Some(detail),
            }
        }
        Err(_) => RouteProbeResult {
            via,
            target,
            status: RouteProbeStatus::Timeout,
            latency_ms: None,
            detail: Some(if via == ConnectionVia::Lan {
                "连接超时（不在同一网段、Wi-Fi 隔离或防火墙拦截）".into()
            } else {
                "中继连接超时".into()
            }),
        },
    }
}

/// 剥离 `ws://` / `/ws` 与查询参数（绝不泄露中继 `?token=` 口令），只保留简洁可读目标。
fn display_target(raw: &str) -> String {
    let base = raw.split(['?', '#']).next().unwrap_or(raw).trim();
    if let Some(rest) = base.strip_prefix("ws://") {
        rest.trim_end_matches("/ws")
            .trim_end_matches('/')
            .to_owned()
    } else {
        base.to_owned()
    }
}

fn classify_probe_error(via: ConnectionVia, err: &TransportError) -> (RouteProbeStatus, String) {
    if matches!(err, TransportError::PublicKeyMismatch(_)) {
        return (
            RouteProbeStatus::KeyMismatch,
            "Hub 公钥不匹配（需重新配对）".into(),
        );
    }
    let raw = err.to_string();
    let lower = raw.to_ascii_lowercase();
    if lower.contains("connection refused")
        || lower.contains("os error 61")
        || lower.contains("os error 111")
        || raw.contains("拒绝连接")
    {
        return (
            RouteProbeStatus::Refused,
            if via == ConnectionVia::Lan {
                "连接被拒（Hub 未启动或端口未监听）".into()
            } else {
                "中继连接被拒".into()
            },
        );
    }
    if lower.contains("unreachable")
        || lower.contains("no route")
        || raw.contains("不可达")
        || lower.contains("network down")
    {
        return (
            RouteProbeStatus::Unreachable,
            if via == ConnectionVia::Lan {
                "网络不可达（不在同一局域网）".into()
            } else {
                "中继网络不可达".into()
            },
        );
    }
    if lower.contains("timed out") || lower.contains("timeout") || raw.contains("超时") {
        return (
            RouteProbeStatus::Timeout,
            if via == ConnectionVia::Lan {
                "连接超时（不在同一网段、Wi-Fi 隔离或防火墙拦截）".into()
            } else {
                "中继连接超时".into()
            },
        );
    }
    (RouteProbeStatus::Failed, raw)
}

fn summarize(
    mode: NetworkMode,
    active_via: Option<ConnectionVia>,
    udp_discovered: &[String],
    routes: &[RouteProbeResult],
) -> String {
    let lan_routes: Vec<&RouteProbeResult> = routes
        .iter()
        .filter(|r| r.via == ConnectionVia::Lan)
        .collect();
    let relay_route = routes.iter().find(|r| r.via == ConnectionVia::Relay);
    if let Some(ok_lan) = lan_routes.iter().find(|r| r.status == RouteProbeStatus::Ok) {
        let ms = ok_lan.latency_ms.unwrap_or(0);
        if mode == NetworkMode::RelayOnly {
            return format!("局域网可直连（{ms} ms），但当前手动设为「仅中继」");
        }
        return if active_via == Some(ConnectionVia::Lan) {
            format!("局域网直连正常（{ms} ms）")
        } else {
            format!("局域网可直连（{ms} ms），即将自动切回直连")
        };
    }
    if !lan_routes.is_empty() {
        if lan_routes
            .iter()
            .any(|r| r.status == RouteProbeStatus::KeyMismatch)
        {
            return "局域网端口可达，但 Hub 公钥不匹配，请重新配对".into();
        }
        if !udp_discovered.is_empty() {
            return "同网段已发现 Hub，但直连端口被拦截（请检查电脑防火墙设置）".into();
        }
        if let Some(relay) = relay_route
            && relay.status == RouteProbeStatus::Ok
        {
            if mode == NetworkMode::LanOnly {
                return "局域网暂不可达；中继可达，但当前手动设为「仅局域网」".into();
            }
            return "局域网暂无法直连（可能不在同一网段或 Wi-Fi 开启了设备隔离），当前可通过中继稳定连接"
                .into();
        }
        return if relay_route.is_some() {
            "局域网与中继均不可达，请检查网络连接与 Hub 是否运行".into()
        } else {
            "局域网不可达且未配置中继地址".into()
        };
    }
    match relay_route {
        Some(relay) if relay.status == RouteProbeStatus::Ok => {
            format!("中继链路正常（{} ms）", relay.latency_ms.unwrap_or(0))
        }
        Some(_) => "中继暂不可达，请检查网络或中继地址".into(),
        None => "未配置可用的局域网或中继地址".into(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use mesh_transport::Channel;

    use super::*;

    struct DummyChannel;

    #[async_trait]
    impl Channel for DummyChannel {
        async fn send(&self, _payload: Vec<u8>) -> Result<(), TransportError> {
            Ok(())
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
            Ok(None)
        }
        async fn close(&self) -> Result<(), TransportError> {
            Ok(())
        }
        fn peer_label(&self) -> String {
            "dummy".into()
        }
    }

    struct MockDiagDialer {
        discovered: Vec<String>,
        lan_outcomes: Mutex<Vec<Result<(), TransportError>>>,
        relay_outcome: Mutex<Option<Result<(), TransportError>>>,
    }

    #[async_trait]
    impl Dialer for MockDiagDialer {
        async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            match endpoint {
                Endpoint::LanWs { .. } => {
                    let res = self
                        .lan_outcomes
                        .lock()
                        .unwrap()
                        .pop()
                        .unwrap_or(Err(TransportError::Connect("connection timed out".into())));
                    res.map(|()| Box::new(DummyChannel) as Box<dyn Channel>)
                }
                Endpoint::WssRelay { .. } => {
                    let res = self
                        .relay_outcome
                        .lock()
                        .unwrap()
                        .take()
                        .unwrap_or(Err(TransportError::Connect("refused".into())));
                    res.map(|()| Box::new(DummyChannel) as Box<dyn Channel>)
                }
            }
        }

        async fn discover_lan_urls(&self, _node_id: &str, _timeout: Duration) -> Vec<String> {
            self.discovered.clone()
        }
    }

    fn sample_config() -> HubConfig {
        HubConfig {
            hub_id: "hub-1".into(),
            name: "Mac".into(),
            lan_urls: vec!["ws://192.168.0.101:39771/ws".into()],
            relay_url: Some("wss://relay.example.com/ws?token=secret123".into()),
            hub_pub_key: Some("pk".into()),
            token: Some("tok".into()),
            network_mode: NetworkMode::Auto,
        }
    }

    #[tokio::test]
    async fn diagnose_reports_ap_isolation_redacts_relay_token_and_detects_firewall() {
        // 1. 局域网超时 + 中继正常 -> 提示客户端隔离/不同网段，且中继目标严格脱敏无 token。
        let dialer = Arc::new(MockDiagDialer {
            discovered: vec![],
            lan_outcomes: Mutex::new(vec![Err(TransportError::Connect(
                "connection timed out".into(),
            ))]),
            relay_outcome: Mutex::new(Some(Ok(()))),
        });
        let report = diagnose_hub(dialer, &sample_config(), Some(ConnectionVia::Relay)).await;
        assert!(report.summary.contains("设备隔离"));
        let relay = report
            .routes
            .iter()
            .find(|r| r.via == ConnectionVia::Relay)
            .expect("relay route");
        assert_eq!(relay.target, "wss://relay.example.com/ws");
        assert!(!relay.target.contains("secret123"));
        assert_eq!(relay.status, RouteProbeStatus::Ok);

        // 2. UDP 发现了 Hub 但 TCP 被拒/超时 -> 明确提示电脑防火墙拦截。
        let fw_dialer = Arc::new(MockDiagDialer {
            discovered: vec!["ws://192.168.145.43:39771/ws".into()],
            lan_outcomes: Mutex::new(vec![
                Err(TransportError::Connect("connection refused".into())),
                Err(TransportError::Connect("connection timed out".into())),
            ]),
            relay_outcome: Mutex::new(Some(Ok(()))),
        });
        let fw_report = diagnose_hub(fw_dialer, &sample_config(), Some(ConnectionVia::Relay)).await;
        assert_eq!(fw_report.udp_discovered, vec!["192.168.145.43:39771"]);
        assert!(fw_report.summary.contains("防火墙"));

        // 3. 局域网直连成功但用户手动仅中继 -> 清晰提醒。
        let mut relay_only = sample_config();
        relay_only.network_mode = NetworkMode::RelayOnly;
        let ok_dialer = Arc::new(MockDiagDialer {
            discovered: vec![],
            lan_outcomes: Mutex::new(vec![Ok(())]),
            relay_outcome: Mutex::new(Some(Ok(()))),
        });
        let ok_report = diagnose_hub(ok_dialer, &relay_only, Some(ConnectionVia::Relay)).await;
        assert!(ok_report.summary.contains("仅中继"));

        // 4. 仅局域网模式且中继可达 -> 提示手动设为仅局域网；非连接拒绝的“拒绝”文案不得误判为 Refused。
        let mut lan_only = sample_config();
        lan_only.network_mode = NetworkMode::LanOnly;
        let d4 = Arc::new(MockDiagDialer {
            discovered: vec![],
            lan_outcomes: Mutex::new(vec![Err(TransportError::Connect("明文 ws 已拒绝".into()))]),
            relay_outcome: Mutex::new(Some(Ok(()))),
        });
        let r4 = diagnose_hub(d4, &lan_only, None).await;
        assert!(r4.summary.contains("仅局域网"));
        let lan4 = r4
            .routes
            .iter()
            .find(|r| r.via == ConnectionVia::Lan)
            .expect("lan");
        assert_eq!(lan4.status, RouteProbeStatus::Failed);
    }
}
