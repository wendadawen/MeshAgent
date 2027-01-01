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
const LAN_HEAD_START: Duration = super::LAN_HEAD_START_DESKTOP;
/// 同局域网零中继 UDP 发现单次等待上限（兼顾 Wi-Fi 丢包重试与快速收敛）。
const LAN_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(400);

pub(super) enum DialError {
    NoEndpoints,
    Cancelled,
    KeyMismatch(String),
    Timeout(String),
    Transient(String),
}

struct DiscoverySpec {
    node_id: String,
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

/// 配对只在兑换前切换线路。
pub(super) async fn dial_relay_candidates(
    dialer: &Arc<dyn Dialer>,
    config: &HubConfig,
    timeout: Duration,
    cancel: Option<&watch::Receiver<bool>>,
) -> Result<(Box<dyn Channel>, ConnectionVia), DialError> {
    dial_route(dialer, config, ConnectionVia::Relay, timeout, cancel).await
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
    let lan = dial_route(
        dialer,
        config,
        ConnectionVia::Lan,
        handshake_timeout,
        cancel_rx,
    );
    let relay = dial_route(
        dialer,
        config,
        ConnectionVia::Relay,
        handshake_timeout,
        cancel_rx,
    );
    race(lan, relay, handshake_timeout, head_start, prefer_relay)
        .await
        .map(|(winner, _)| winner)
}

/// 优先路线先出发，失败立即放行另一条。中继先到时交还仍在进行的直连候选。
pub(super) async fn race<T, F: Future<Output = Result<T, DialError>>>(
    lan: F,
    relay: F,
    timeout: Duration,
    head_start: Duration,
    prefer_relay: bool,
) -> Result<(T, Option<Pin<Box<F>>>), DialError> {
    let mut lan = Box::pin(lan);
    let mut relay = Box::pin(relay);
    let delay = if prefer_relay {
        (timeout / 2).max(Duration::from_secs(3))
    } else {
        head_start
    };
    let first = if prefer_relay { &mut relay } else { &mut lan };
    let early = tokio::time::timeout(delay.min(timeout), first).await;
    let (lan_first, result) = match early {
        Ok(Ok(winner)) => return Ok((winner, None)),
        Ok(Err(err)) => (!prefer_relay, Err(err)),
        Err(_) => tokio::select! {
            biased;
            res=&mut lan=>(true,res),
            res=&mut relay=>(false,res),
        },
    };
    match result {
        Ok(winner) => Ok((winner, (!lan_first && !prefer_relay).then_some(lan))),
        Err(DialError::Cancelled) => Err(DialError::Cancelled),
        Err(err) => {
            let other = if lan_first { relay.await } else { lan.await };
            other.map(|winner| (winner, None)).map_err(|second| {
                let (lan_err, relay_err) = if lan_first {
                    (err, second)
                } else {
                    (second, err)
                };
                // 中继公钥不匹配必须报告，旧直连地址失配不能掩盖其他候选的瞬态错误。
                match (lan_err, relay_err) {
                    (lan, DialError::NoEndpoints) => lan,
                    (_, relay) => relay,
                }
            })
        }
    }
}

pub(super) async fn dial_route(
    dialer: &Arc<dyn Dialer>,
    config: &HubConfig,
    via: ConnectionVia,
    timeout: Duration,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<(Box<dyn Channel>, ConnectionVia), DialError> {
    let endpoints = build_endpoints(config)
        .into_iter()
        .find_map(|(route, eps)| (route == via).then_some(eps))
        .unwrap_or_default();
    let discovery = match via {
        ConnectionVia::Lan => discovery_spec(config),
        ConnectionVia::Relay => None,
    };
    if endpoints.is_empty() && discovery.is_none() {
        return Err(DialError::NoEndpoints);
    }
    let mut tasks = tokio::task::JoinSet::new();
    let mut seen = HashSet::new();
    let mut start = |tasks: &mut tokio::task::JoinSet<_>, endpoint: Endpoint| {
        if let Endpoint::LanWs { url, .. } = &endpoint
            && !seen.insert(normalize_remote_lan_ws_url(url).unwrap_or_else(|| url.clone()))
        {
            return;
        }
        let dialer = dialer.clone();
        tasks.spawn(async move { dialer.connect(&endpoint).await });
    };
    for ep in endpoints {
        start(&mut tasks, ep);
    }
    let mut discover: Option<DiscoveryFuture> = discovery.map(|spec| {
        let d = dialer.clone();
        Box::pin(async move {
            d.discover_lan_urls(&spec.node_id, LAN_DISCOVERY_TIMEOUT.min(timeout))
                .await
        }) as DiscoveryFuture
    });
    let mut cancel = cancel_rx.cloned();
    let deadline = Instant::now() + timeout;
    let mut transient = None;
    let mut mismatch = None;
    while !tasks.is_empty() || discover.is_some() {
        tokio::select! {
            biased;
            _=async {match &mut cancel {Some(rx)=>until_cancelled(rx).await,None=>std::future::pending().await}}=>return Err(DialError::Cancelled),
            _=sleep_until(deadline)=>return Err(DialError::Timeout("建立通道超时".into())),
            urls=async {match &mut discover {Some(d)=>d.await,None=>std::future::pending().await}}=>{
                discover=None;
                for raw in urls {
                    if let Some(url)=normalize_remote_lan_ws_url(&raw){
                        start(&mut tasks,Endpoint::LanWs{url,expected_pub_key:config.hub_pub_key.clone()});
                    }
                }
            }
            Some(res)=tasks.join_next(),if !tasks.is_empty()=>match res{
                Ok(Ok(channel))=>return Ok((channel,via)),
                Ok(Err(TransportError::PublicKeyMismatch(msg)))=>mismatch=Some(msg),
                Ok(Err(err))=>transient=Some(err.to_string()),
                Err(err)=>transient=Some(err.to_string()),
            }
        }
    }
    if transient.is_none()
        && let Some(detail) = mismatch
    {
        return Err(DialError::KeyMismatch(detail));
    }
    Err(DialError::Transient(
        transient.unwrap_or_else(|| "未发现局域网地址".into()),
    ))
}

#[cfg(test)]
#[path = "routes_tests.rs"]
mod tests;
