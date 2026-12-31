//! 初次连接、配对和每次重连共用同一份候选构建、零中继局域网发现与 Happy Eyeballs 错峰竞速拨号逻辑。

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use mesh_transport::{
    Channel, Dialer, Endpoint, TransportError, is_loopback_lan_url, normalize_remote_lan_ws_url,
};
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

use crate::traits::{ConnectionVia, HubConfig, NetworkMode};

use super::until_cancelled;

/// 自动模式下给局域网直连（含同网段 UDP 发现）的优先窗口：同网段通常在 10–50ms 内完成握手，不触发中继拨号；
/// 离开局域网（5G/访客 Wi-Fi）时仅等待 300ms 即并发起拨中继，消除原先 2s 串行空等。
const LAN_HEAD_START: Duration = Duration::from_millis(300);
/// 同局域网零中继 UDP 发现单次等待上限（兼顾 Wi-Fi 丢包重试与快速收敛）。
const LAN_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(400);

pub(super) enum DialError {
    NoEndpoints,
    Cancelled,
    KeyMismatch(String),
    Timeout(String),
    Transient(String),
}

struct DialPlan {
    discovery: Option<DiscoverySpec>,
    handshake_timeout: Duration,
    head_start: Duration,
    prefer_relay: bool,
}

struct DiscoverySpec {
    node_id: String,
    expected_pub_key: Option<String>,
}

type DiscoveryFuture = Pin<Box<dyn Future<Output = Vec<String>> + Send>>;

fn is_loopback_only_hub(cfg: &HubConfig) -> bool {
    !cfg.lan_urls.is_empty() && cfg.lan_urls.iter().all(|u| is_loopback_lan_url(u))
}

/// 是否允许对当前 Hub 发起同局域网 UDP 自动发现（仅中继模式与本机回环桌面 Hub 不发广播）。
pub(super) fn allows_lan_discovery(cfg: &HubConfig) -> bool {
    cfg.network_mode != NetworkMode::RelayOnly
        && !cfg.hub_id.trim().is_empty()
        && !is_loopback_only_hub(cfg)
}

fn discovery_spec(cfg: &HubConfig) -> Option<DiscoverySpec> {
    allows_lan_discovery(cfg).then(|| DiscoverySpec {
        node_id: cfg.hub_id.clone(),
        expected_pub_key: cfg.hub_pub_key.clone(),
    })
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

/// 仅并发探测局域网直连候选（含同局域网 UDP 发现，供稳态「中继 → 局域网」后台探优使用，绝不拨中继）。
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
        DialPlan {
            discovery: discovery_spec(config),
            handshake_timeout: timeout,
            head_start: timeout,
            prefer_relay: false,
        },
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
        DialPlan {
            discovery: None,
            handshake_timeout: timeout,
            head_start: timeout,
            prefer_relay: false,
        },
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

pub(super) async fn dial_candidates_with_head_start(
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
    let discovery = discovery_spec(config);
    if lan_endpoints.is_empty() && relay_endpoints.is_empty() && discovery.is_none() {
        return Err(DialError::NoEndpoints);
    }
    dial_groups(
        dialer,
        lan_endpoints,
        relay_endpoints,
        DialPlan {
            discovery,
            handshake_timeout,
            head_start,
            prefer_relay,
        },
        cancel_rx,
    )
    .await
}

async fn wait_discovery(slot: &mut Option<DiscoveryFuture>) -> Vec<String> {
    match slot.as_mut() {
        Some(fut) => {
            let urls = fut.await;
            *slot = None;
            urls
        }
        None => std::future::pending().await,
    }
}

async fn dial_groups(
    dialer: &Arc<dyn Dialer>,
    mut lan_endpoints: Vec<Endpoint>,
    mut relay_endpoints: Vec<Endpoint>,
    plan: DialPlan,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<(Box<dyn Channel>, ConnectionVia), DialError> {
    let DialPlan {
        mut discovery,
        handshake_timeout,
        head_start,
        prefer_relay,
    } = plan;
    if lan_endpoints.is_empty() && relay_endpoints.is_empty() && discovery.is_none() {
        return Err(DialError::NoEndpoints);
    }
    let has_lan = !lan_endpoints.is_empty() || discovery.is_some();
    let has_relay = !relay_endpoints.is_empty();
    let overall_deadline = Instant::now() + handshake_timeout;
    // 局域网降级期优先走中继时给予充足先发窗口，避免 300ms/600ms 到点立即并发拨坏 LAN 抢跑进入黑洞。
    let effective_head_start = if prefer_relay && has_relay {
        (handshake_timeout / 2)
            .max(Duration::from_secs(3))
            .min(handshake_timeout)
    } else {
        head_start
    };
    let head_start_deadline = overall_deadline.min(Instant::now() + effective_head_start);
    let discovery_timeout = LAN_DISCOVERY_TIMEOUT.min(handshake_timeout);
    let discovery_pub_key = discovery
        .as_ref()
        .and_then(|spec| spec.expected_pub_key.clone());

    let mut seen_lan_urls: HashSet<String> = lan_endpoints
        .iter()
        .filter_map(|ep| match ep {
            Endpoint::LanWs { url, .. } => {
                normalize_remote_lan_ws_url(url).or_else(|| Some(url.clone()))
            }
            Endpoint::WssRelay { .. } => None,
        })
        .collect();

    let spawn_batch = |tasks: &mut tokio::task::JoinSet<_>, endpoints: &mut Vec<Endpoint>| {
        for endpoint in endpoints.drain(..) {
            let dialer = Arc::clone(dialer);
            tasks.spawn(async move { dialer.connect(&endpoint).await });
        }
    };
    let start_lan_phase = |lan_tasks: &mut tokio::task::JoinSet<_>,
                           lan_endpoints: &mut Vec<Endpoint>,
                           discovery: &mut Option<DiscoverySpec>,
                           discover_fut: &mut Option<DiscoveryFuture>| {
        spawn_batch(lan_tasks, lan_endpoints);
        if let Some(spec) = discovery.take() {
            let dialer = Arc::clone(dialer);
            *discover_fut = Some(Box::pin(async move {
                dialer
                    .discover_lan_urls(&spec.node_id, discovery_timeout)
                    .await
            }));
        }
    };

    let mut lan_tasks = tokio::task::JoinSet::new();
    let mut relay_tasks = tokio::task::JoinSet::new();
    let mut discover_fut: Option<DiscoveryFuture> = None;
    let mut lan_started = !has_lan;
    let mut relay_started = !has_relay;
    if prefer_relay && has_relay {
        spawn_batch(&mut relay_tasks, &mut relay_endpoints);
        relay_started = true;
    } else if has_lan {
        start_lan_phase(
            &mut lan_tasks,
            &mut lan_endpoints,
            &mut discovery,
            &mut discover_fut,
        );
        lan_started = true;
    } else {
        spawn_batch(&mut relay_tasks, &mut relay_endpoints);
        relay_started = true;
    }

    let mut cancel_owned = cancel_rx.cloned();
    let mut last_error = String::from("建立通道超时");
    let mut last_lan_error: Option<String> = None;
    let mut lan_key_rejected: Option<String> = None;
    let mut relay_key_rejected: Option<String> = None;
    let mut lan_transient_failed = false;
    let mut relay_transient_failed = false;
    let mut timed_out = false;

    loop {
        if lan_started
            && relay_started
            && lan_tasks.is_empty()
            && relay_tasks.is_empty()
            && discover_fut.is_none()
        {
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
                if has_lan && (!lan_started || !lan_tasks.is_empty() || discover_fut.is_some()) {
                    lan_transient_failed = true;
                }
                if has_relay && (!relay_started || !relay_tasks.is_empty()) {
                    relay_transient_failed = true;
                }
                lan_tasks.abort_all();
                relay_tasks.abort_all();
                break;
            }
            discovered = wait_discovery(&mut discover_fut) => {
                for raw in discovered {
                    if let Some(url) = normalize_remote_lan_ws_url(&raw)
                        && seen_lan_urls.insert(url.clone())
                    {
                        let ep = Endpoint::LanWs {
                            url,
                            expected_pub_key: discovery_pub_key.clone(),
                        };
                        let dialer = Arc::clone(dialer);
                        lan_tasks.spawn(async move { dialer.connect(&ep).await });
                    }
                }
                if lan_tasks.is_empty() && !relay_started {
                    spawn_batch(&mut relay_tasks, &mut relay_endpoints);
                    relay_started = true;
                }
            }
            Some(joined) = lan_tasks.join_next(), if !lan_tasks.is_empty() => {
                match joined {
                    Ok(Ok(channel)) => {
                        lan_tasks.abort_all();
                        relay_tasks.abort_all();
                        return Ok((channel, ConnectionVia::Lan));
                    }
                    Ok(Err(TransportError::PublicKeyMismatch(detail))) => {
                        tracing::warn!(%detail, "局域网候选公钥校验失败");
                        lan_key_rejected = Some(detail.clone());
                        last_lan_error = Some(detail.clone());
                        last_error = detail;
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        tracing::debug!(error = %msg, "局域网候选直连失败");
                        lan_transient_failed = true;
                        last_lan_error = Some(msg.clone());
                        last_error = msg;
                    }
                    Err(_) => {
                        lan_transient_failed = true;
                    }
                }
                if lan_tasks.is_empty() && discover_fut.is_none() && !relay_started {
                    spawn_batch(&mut relay_tasks, &mut relay_endpoints);
                    relay_started = true;
                }
            }
            Some(joined) = relay_tasks.join_next(), if !relay_tasks.is_empty() => {
                match joined {
                    Ok(Ok(channel)) => {
                        if has_lan {
                            tracing::info!(
                                lan_failed = lan_transient_failed,
                                lan_pending = !lan_tasks.is_empty(),
                                last_lan_error = last_lan_error.as_deref().unwrap_or("超时未响应"),
                                "局域网直连未胜出，当前已通过中继建立连接"
                            );
                        }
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
                    start_lan_phase(
                        &mut lan_tasks,
                        &mut lan_endpoints,
                        &mut discovery,
                        &mut discover_fut,
                    );
                    lan_started = true;
                }
            }
            _ = sleep_until(head_start_deadline), if secondary_pending => {
                if !relay_started {
                    spawn_batch(&mut relay_tasks, &mut relay_endpoints);
                    relay_started = true;
                }
                if !lan_started {
                    start_lan_phase(
                        &mut lan_tasks,
                        &mut lan_endpoints,
                        &mut discovery,
                        &mut discover_fut,
                    );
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
#[path = "routes_tests.rs"]
mod tests;
