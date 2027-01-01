//! 同局域网零中继自动发现（轻量 UDP 定向/广播探测与单播应答）。
//!
//! 仅用于已配对 Link 在中继不可达或宿主机换 Wi-Fi/热点变更内网 IP 时实时找回 Hub 的直连地址；
//! 发现得到的候选地址仍必须通过 Noise XX 钉扎公钥校验后才能建立会话。

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use if_addrs::{IfAddr, Interface};
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, warn};

use crate::shared::{unmap_ipv4, wait_watch_true};

use super::addrs::{is_physical_lan_v4_iface, probe_ipv6_dual_stack};
use super::{detect_lan_addrs, filter_remote_lan_addrs, is_allowed_lan_addr, lan_url};

/// 同局域网 UDP 发现固定端口（与默认 WebSocket 监听端口 39771 相邻）。
pub const LAN_DISCOVERY_PORT: u16 = 39772;

const DISCOVERY_VERSION: u8 = 1;
const MAX_PACKET_BYTES: usize = 1024;
const MAX_REPLY_ADDRS: usize = 8;
const MAX_REPLIES_PER_SEC: u32 = 20;

#[derive(Debug, Serialize, Deserialize)]
struct ProbePacket {
    v: u8,
    probe: String,
    node_id: String,
    nonce: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct ReplyPacket {
    v: u8,
    reply: String,
    node_id: String,
    nonce: String,
    port: u16,
    #[serde(default)]
    addrs: Vec<String>,
}

/// 判断给定监听地址是否实际暴露非回环 IPv4 监听能力（纯 IPv6 或仅 v6-only 通配监听不启动 IPv4 UDP 应答）。
fn has_ipv4_listener(listen_sock: SocketAddr, v6_dual_stack: bool) -> bool {
    if listen_sock.port() == 0 {
        return false;
    }
    let ip = unmap_ipv4(listen_sock.ip());
    if ip.is_loopback() {
        return false;
    }
    match ip {
        IpAddr::V4(_) => true,
        IpAddr::V6(v6) => v6.is_unspecified() && v6_dual_stack,
    }
}

/// Hub 侧局域网 UDP 发现应答器（仅在非回环 IPv4 监听时启动，只响应匹配本机 `node_id` 的探测包）。
pub struct LanDiscoveryResponder;

impl LanDiscoveryResponder {
    /// 当 `listen_addr` 具备非回环 IPv4 监听能力时，在固定 UDP 发现端口启动后台应答任务；失败仅记告警不阻塞启动。
    pub fn spawn(
        node_id: String,
        listen_addr: String,
        stop_rx: watch::Receiver<bool>,
    ) -> Option<JoinHandle<()>> {
        let listen_sock: SocketAddr = listen_addr.parse().ok()?;
        if !has_ipv4_listener(listen_sock, probe_ipv6_dual_stack()) {
            return None;
        }
        let bind_addr = SocketAddr::from(([0, 0, 0, 0], LAN_DISCOVERY_PORT));
        Self::spawn_on(bind_addr, node_id, listen_addr, stop_rx)
    }

    fn spawn_on(
        bind_addr: SocketAddr,
        node_id: String,
        listen_addr: String,
        mut stop_rx: watch::Receiver<bool>,
    ) -> Option<JoinHandle<()>> {
        let listen_port = listen_addr.parse::<SocketAddr>().ok()?.port();
        if listen_port == 0 {
            return None;
        }
        let socket = match bind_reusable_udp(bind_addr) {
            Ok(sock) => sock,
            Err(err) => {
                warn!(addr = %bind_addr, error = %err, "绑定局域网 UDP 发现端口失败，已跳过");
                return None;
            }
        };
        let handle = tokio::spawn(async move {
            let mut buf = [0u8; MAX_PACKET_BYTES];
            let mut window_start = Instant::now();
            let mut window_replies = 0u32;
            loop {
                tokio::select! {
                    biased;
                    _ = wait_watch_true(&mut stop_rx) => break,
                    recv = socket.recv_from(&mut buf) => {
                        let Ok((len, peer)) = recv else {
                            continue;
                        };
                        let Ok(pkt) = serde_json::from_slice::<ProbePacket>(&buf[..len]) else {
                            continue;
                        };
                        if pkt.v != DISCOVERY_VERSION
                            || pkt.probe != "mesh"
                            || pkt.node_id != node_id
                            || !is_valid_nonce(&pkt.nonce)
                        {
                            continue;
                        }
                        let now = Instant::now();
                        if now.duration_since(window_start) >= Duration::from_secs(1) {
                            window_start = now;
                            window_replies = 0;
                        }
                        if window_replies >= MAX_REPLIES_PER_SEC {
                            continue;
                        }
                        window_replies += 1;
                        let mut addrs = filter_remote_lan_addrs(detect_lan_addrs(&listen_addr));
                        addrs.truncate(MAX_REPLY_ADDRS);
                        let reply = ReplyPacket {
                            v: DISCOVERY_VERSION,
                            reply: "mesh".to_owned(),
                            node_id: node_id.clone(),
                            nonce: pkt.nonce,
                            port: listen_port,
                            addrs,
                        };
                        if let Ok(bytes) = serde_json::to_vec(&reply) {
                            let _ = socket.send_to(&bytes, peer).await;
                        }
                    }
                }
            }
        });
        Some(handle)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbePlan {
    bind_ip: Ipv4Addr,
    targets: Vec<SocketAddr>,
}

/// 在当前所在局域网/热点子网内零中继探测指定 `node_id` 的实时直连 WebSocket 地址。
///
/// 对每张活跃物理 IPv4 局域网/热点网卡分别绑定独立源地址发广播，并额外保留 `0.0.0.0` 兜底，
/// 确保手机开热点（默认路由在 5G 蜂窝）或多网卡 VPN 宿主机也能把探测包送到真实局域网。
pub async fn discover_hub_lan_urls(node_id: &str, timeout: Duration) -> Vec<String> {
    let trimmed = node_id.trim();
    if trimmed.is_empty() || timeout.is_zero() {
        return Vec::new();
    }
    let interfaces = if_addrs::get_if_addrs().unwrap_or_default();
    let plans = probe_plans_from_interfaces(&interfaces, LAN_DISCOVERY_PORT);
    discover_hub_lan_urls_with_plans(trimmed, timeout, &plans, false).await
}

async fn discover_hub_lan_urls_with_plans(
    node_id: &str,
    timeout: Duration,
    plans: &[ProbePlan],
    allow_loopback: bool,
) -> Vec<String> {
    if plans.is_empty() {
        return Vec::new();
    }
    let nonce = generate_nonce();
    let probe = ProbePacket {
        v: DISCOVERY_VERSION,
        probe: "mesh".to_owned(),
        node_id: node_id.to_owned(),
        nonce: nonce.clone(),
    };
    let Ok(payload) = serde_json::to_vec(&probe) else {
        return Vec::new();
    };
    let deadline = tokio::time::Instant::now() + timeout;
    let retry_at =
        (timeout >= Duration::from_millis(160)).then(|| tokio::time::Instant::now() + timeout / 2);

    let mut tasks = JoinSet::new();
    for plan in plans {
        if plan.targets.is_empty() {
            continue;
        }
        let Ok(socket) = UdpSocket::bind(SocketAddr::from((plan.bind_ip, 0))).await else {
            continue;
        };
        let _ = socket.set_broadcast(true);
        let ctx = SocketProbeCtx {
            payload: payload.clone(),
            targets: plan.targets.clone(),
            node_id: node_id.to_owned(),
            nonce: nonce.clone(),
            deadline,
            retry_at,
            allow_loopback,
        };
        tasks.spawn(async move { run_socket_probe(socket, ctx).await });
    }

    while let Some(joined) = tasks.join_next().await {
        if let Ok(found) = joined
            && !found.is_empty()
        {
            tasks.abort_all();
            debug!(node_id = %node_id, count = found.len(), "局域网 UDP 发现命中 Hub 直连地址");
            return found;
        }
    }
    Vec::new()
}

struct SocketProbeCtx {
    payload: Vec<u8>,
    targets: Vec<SocketAddr>,
    node_id: String,
    nonce: String,
    deadline: tokio::time::Instant,
    retry_at: Option<tokio::time::Instant>,
    allow_loopback: bool,
}

async fn run_socket_probe(socket: UdpSocket, ctx: SocketProbeCtx) -> Vec<String> {
    send_probe_burst(&socket, &ctx.payload, &ctx.targets).await;
    let mut retried = false;
    let mut buf = [0u8; MAX_PACKET_BYTES];
    let mut found = Vec::new();
    loop {
        let next_tick = match ctx.retry_at {
            Some(at) if !retried => at.min(ctx.deadline),
            _ => ctx.deadline,
        };
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(next_tick) => {
                if let Some(at) = ctx.retry_at && !retried && tokio::time::Instant::now() >= at && at < ctx.deadline {
                    retried = true;
                    send_probe_burst(&socket, &ctx.payload, &ctx.targets).await;
                    continue;
                }
                break;
            }
            recv = socket.recv_from(&mut buf) => {
                let (len, src) = match recv {
                    Ok(pair) => pair,
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::Interrupted
                                | std::io::ErrorKind::WouldBlock
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => break,
                };
                let Ok(reply) = serde_json::from_slice::<ReplyPacket>(&buf[..len]) else {
                    continue;
                };
                if reply.v != DISCOVERY_VERSION
                    || reply.reply != "mesh"
                    || reply.node_id != ctx.node_id
                    || reply.nonce != ctx.nonce
                    || reply.port == 0
                {
                    continue;
                }
                push_valid_candidate(&mut found, SocketAddr::new(src.ip(), reply.port), ctx.allow_loopback);
                for raw in reply.addrs.into_iter().take(MAX_REPLY_ADDRS) {
                    if let Ok(sock) = raw.parse::<SocketAddr>() {
                        push_valid_candidate(&mut found, sock, ctx.allow_loopback);
                    }
                }
                if !found.is_empty() {
                    break;
                }
            }
        }
    }
    found
}

fn push_valid_candidate(out: &mut Vec<String>, sock: SocketAddr, allow_loopback: bool) {
    let ip = unmap_ipv4(sock.ip());
    if !allow_loopback && ip.is_loopback() {
        return;
    }
    let normalized = SocketAddr::new(ip, sock.port());
    if !is_allowed_lan_addr(normalized) {
        return;
    }
    let url = lan_url(&normalized.to_string());
    if !out.contains(&url) {
        out.push(url);
    }
}

async fn send_probe_burst(socket: &UdpSocket, payload: &[u8], targets: &[SocketAddr]) {
    for target in targets {
        let _ = socket.send_to(payload, target).await;
    }
}

fn probe_plans_from_interfaces(interfaces: &[Interface], port: u16) -> Vec<ProbePlan> {
    let global = SocketAddr::from((Ipv4Addr::BROADCAST, port));
    let mut plans: Vec<ProbePlan> = Vec::new();
    let mut fallback_targets = Vec::new();
    for iface in interfaces {
        if !is_physical_lan_v4_iface(iface) {
            continue;
        }
        let IfAddr::V4(v4) = &iface.addr else {
            continue;
        };
        if !is_allowed_lan_addr(SocketAddr::new(IpAddr::V4(v4.ip), port)) {
            continue;
        }
        let bcast = v4
            .broadcast
            .filter(|ip| !ip.is_unspecified())
            .unwrap_or_else(|| {
                let ip_bits = u32::from(v4.ip);
                let mask_bits = u32::from(v4.netmask);
                Ipv4Addr::from(ip_bits | !mask_bits)
            });
        if bcast.is_unspecified() || bcast.is_loopback() || bcast == v4.ip {
            continue;
        }
        let directed = SocketAddr::from((bcast, port));
        if !fallback_targets.contains(&directed) {
            fallback_targets.push(directed);
        }
        if !plans.iter().any(|p| p.bind_ip == v4.ip) {
            let mut targets = vec![directed];
            if directed != global {
                targets.push(global);
            }
            plans.push(ProbePlan {
                bind_ip: v4.ip,
                targets,
            });
        }
    }
    if !fallback_targets.contains(&global) {
        fallback_targets.push(global);
    }
    plans.push(ProbePlan {
        bind_ip: Ipv4Addr::UNSPECIFIED,
        targets: fallback_targets,
    });
    plans
}

fn bind_reusable_udp(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    let std_sock: std::net::UdpSocket = sock.into();
    UdpSocket::from_std(std_sock)
}

fn is_valid_nonce(nonce: &str) -> bool {
    (8..=64).contains(&nonce.len()) && nonce.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn generate_nonce() -> String {
    let a = RandomState::new().hash_one(1u64);
    let b = RandomState::new().hash_one(2u64);
    format!("{a:016x}{b:016x}")
}

#[cfg(test)]
mod tests {
    use if_addrs::{IfOperStatus, Ifv4Addr};

    use super::*;

    #[tokio::test]
    async fn responder_answers_matching_node_id_and_ignores_other_nodes() {
        let probe_sock = bind_reusable_udp(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind");
        let responder_addr = probe_sock.local_addr().expect("addr");
        drop(probe_sock);

        let (stop_tx, stop_rx) = watch::channel(false);
        let handle = LanDiscoveryResponder::spawn_on(
            responder_addr,
            "node-target".to_owned(),
            "127.0.0.1:39771".to_owned(),
            stop_rx,
        )
        .expect("responder");

        let plans = vec![ProbePlan {
            bind_ip: Ipv4Addr::UNSPECIFIED,
            targets: vec![responder_addr],
        }];
        let found =
            discover_hub_lan_urls_with_plans("node-target", Duration::from_secs(1), &plans, true)
                .await;
        assert_eq!(found, vec!["ws://127.0.0.1:39771/ws"]);

        let missed =
            discover_hub_lan_urls_with_plans("node-other", Duration::from_millis(80), &plans, true)
                .await;
        assert!(missed.is_empty(), "不匹配的 node_id 必须静默忽略");

        let _ = stop_tx.send(true);
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("responder 应在停机信号后退出")
            .expect("join");
    }

    #[test]
    fn loopback_listen_addr_skips_responder_and_probe_plans_bind_physical_nics_only() {
        let (_tx, rx) = watch::channel(false);
        assert!(
            LanDiscoveryResponder::spawn("n1".into(), "127.0.0.1:39771".into(), rx).is_none(),
            "仅回环监听不得占用全局 UDP 发现端口"
        );
        let ifaces = vec![
            Interface {
                name: "ap0".into(),
                addr: IfAddr::V4(Ifv4Addr {
                    ip: Ipv4Addr::new(192, 168, 145, 199),
                    netmask: Ipv4Addr::new(255, 255, 255, 0),
                    prefixlen: 24,
                    broadcast: None,
                }),
                index: Some(1),
                oper_status: IfOperStatus::Up,
                is_p2p: false,
                mac_addr: None,
                #[cfg(windows)]
                adapter_name: "ap0".into(),
            },
            Interface {
                name: "utun4".into(),
                addr: IfAddr::V4(Ifv4Addr {
                    ip: Ipv4Addr::new(192, 168, 255, 10),
                    netmask: Ipv4Addr::new(255, 255, 255, 0),
                    prefixlen: 24,
                    broadcast: None,
                }),
                index: Some(2),
                oper_status: IfOperStatus::Up,
                is_p2p: true,
                mac_addr: None,
                #[cfg(windows)]
                adapter_name: "utun4".into(),
            },
            Interface {
                name: "docker0".into(),
                addr: IfAddr::V4(Ifv4Addr {
                    ip: Ipv4Addr::new(172, 17, 0, 1),
                    netmask: Ipv4Addr::new(255, 255, 0, 0),
                    prefixlen: 16,
                    broadcast: None,
                }),
                index: Some(3),
                oper_status: IfOperStatus::Up,
                is_p2p: false,
                mac_addr: None,
                #[cfg(windows)]
                adapter_name: "docker0".into(),
            },
            Interface {
                name: "lo0".into(),
                addr: IfAddr::V4(Ifv4Addr {
                    ip: Ipv4Addr::LOCALHOST,
                    netmask: Ipv4Addr::new(255, 0, 0, 0),
                    prefixlen: 8,
                    broadcast: None,
                }),
                index: Some(4),
                oper_status: IfOperStatus::Up,
                is_p2p: false,
                mac_addr: None,
                #[cfg(windows)]
                adapter_name: "lo0".into(),
            },
        ];
        let plans = probe_plans_from_interfaces(&ifaces, LAN_DISCOVERY_PORT);
        assert_eq!(
            plans,
            vec![
                ProbePlan {
                    bind_ip: Ipv4Addr::new(192, 168, 145, 199),
                    targets: vec![
                        SocketAddr::from(([192, 168, 145, 255], LAN_DISCOVERY_PORT)),
                        SocketAddr::from(([255, 255, 255, 255], LAN_DISCOVERY_PORT)),
                    ],
                },
                ProbePlan {
                    bind_ip: Ipv4Addr::UNSPECIFIED,
                    targets: vec![
                        SocketAddr::from(([192, 168, 145, 255], LAN_DISCOVERY_PORT)),
                        SocketAddr::from(([255, 255, 255, 255], LAN_DISCOVERY_PORT)),
                    ],
                },
            ]
        );
    }

    #[test]
    fn ipv6_only_listener_skips_v4_responder_and_zero_broadcast_falls_back_to_netmask() {
        assert!(has_ipv4_listener(
            "0.0.0.0:39771".parse().expect("v4"),
            false
        ));
        assert!(has_ipv4_listener(
            "[::ffff:192.168.1.9]:39771".parse().expect("mapped v4"),
            false
        ));
        assert!(!has_ipv4_listener(
            "[fd00::1]:39771".parse().expect("v6 ula"),
            true
        ));
        assert!(!has_ipv4_listener(
            "[::]:39771".parse().expect("v6 any"),
            false
        ));
        assert!(has_ipv4_listener(
            "[::]:39771".parse().expect("v6 any dual"),
            true
        ));
        let (_tx, rx) = watch::channel(false);
        assert!(
            LanDiscoveryResponder::spawn("n1".into(), "[fd00::1]:39771".into(), rx).is_none(),
            "纯 IPv6 监听不得启动 IPv4 UDP 发现应答器"
        );

        let ifaces = vec![Interface {
            name: "wlan0".into(),
            addr: IfAddr::V4(Ifv4Addr {
                ip: Ipv4Addr::new(192, 168, 50, 12),
                netmask: Ipv4Addr::new(255, 255, 255, 0),
                prefixlen: 24,
                broadcast: Some(Ipv4Addr::UNSPECIFIED),
            }),
            index: Some(1),
            oper_status: IfOperStatus::Up,
            is_p2p: false,
            mac_addr: None,
            #[cfg(windows)]
            adapter_name: "wlan0".into(),
        }];
        let plans = probe_plans_from_interfaces(&ifaces, LAN_DISCOVERY_PORT);
        assert_eq!(plans[0].bind_ip, Ipv4Addr::new(192, 168, 50, 12));
        assert_eq!(
            plans[0].targets[0],
            SocketAddr::from(([192, 168, 50, 255], LAN_DISCOVERY_PORT))
        );
    }
}
