//! 局域网可用接入地址探测（枚举活跃网卡并结合系统路由出口排序，零发包）。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

use if_addrs::Interface;

use super::is_allowed_lan_addr;
use crate::pairing::MAX_PAIRING_LAN_ADDRS;

/// 路由表探测目标：覆盖公网默认出口与常见局域网/热点私网段（UDP `connect` 不发包）。
const V4_PROBES: &[&str] = &[
    "1.1.1.1:53",
    "8.8.8.8:53",
    "192.0.2.1:80",
    "192.168.1.1:80",
    "192.168.0.1:80",
    "172.20.10.1:80",
    "10.0.0.1:80",
];

const V6_PROBES: &[&str] = &["[fd00::1]:80", "[fc00::1]:80", "[2001:db8::1]:80"];

/// 探测当前平台 IPv6 套接字默认是否开启双栈（`IPV6_V6ONLY == false`）。
pub(super) fn probe_ipv6_dual_stack() -> bool {
    socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None)
        .and_then(|sock| sock.only_v6())
        .map(|v6_only| !v6_only)
        .unwrap_or(false)
}

/// 通配监听枚举活跃网卡并结合路由出口排序（`[::]:port` 在双栈下同时枚举 IPv4 私网与 IPv6 ULA），
/// 裁剪至配对码上限后末尾追加同族回环；具体地址也须能通过配对解码校验。
pub fn detect_lan_addrs(listen_addr: &str) -> Vec<String> {
    detect_lan_addrs_inner(listen_addr, probe_ipv6_dual_stack())
}

fn detect_lan_addrs_inner(listen_addr: &str, v6_dual_stack: bool) -> Vec<String> {
    let Ok(addr) = listen_addr.parse::<SocketAddr>() else {
        return Vec::new();
    };
    if !addr.ip().is_unspecified() {
        return is_allowed_lan_addr(addr)
            .then(|| addr.to_string())
            .into_iter()
            .collect();
    }
    let loopback_ip = if addr.is_ipv4() {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        IpAddr::V6(Ipv6Addr::LOCALHOST)
    };
    let mut loopback = addr;
    loopback.set_ip(loopback_ip);
    if !is_allowed_lan_addr(loopback) {
        return Vec::new();
    }
    let interfaces = if_addrs::get_if_addrs().unwrap_or_default();
    let include_v4 = addr.is_ipv4() || v6_dual_stack;
    let include_v6 = addr.is_ipv6();
    collect_and_rank_lan_addrs(&interfaces, include_v4, include_v6, addr.port(), loopback)
}

/// 仅按 IP 段估算基础优先级（无网卡元数据时兜底）。
fn ip_base_tier(ip: IpAddr) -> u8 {
    match ip {
        IpAddr::V4(v4) => {
            if is_fake_ip_tun(v4) {
                4
            } else if is_cgnat(v4) {
                2
            } else if v4.is_private() {
                0
            } else {
                1
            }
        }
        IpAddr::V6(_) => 0,
    }
}

fn is_cgnat(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 100 && (64..=127).contains(&b)
}

fn is_fake_ip_tun(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 198 && (b == 18 || b == 19)
}

fn has_prefix_ci(name: &str, prefixes: &[&str]) -> bool {
    let lower = name.to_ascii_lowercase();
    prefixes.iter().any(|p| lower.starts_with(p))
}

fn has_substring_ci(name: &str, needles: &[&str]) -> bool {
    let lower = name.to_ascii_lowercase();
    needles.iter().any(|n| lower.contains(n))
}

fn is_apple_internal_iface(name: &str) -> bool {
    has_prefix_ci(name, &["awdl", "llw", "anpi"])
}

fn is_virtual_bridge_iface(name: &str) -> bool {
    // 故意不排除裸 `bridge*`（macOS 热点/互联网共享 `bridge100` 与雷电网桥 `bridge0` 属于真实局域网桥）。
    has_prefix_ci(
        name,
        &[
            "docker",
            "veth",
            "vmnet",
            "vboxnet",
            "virbr",
            "br-",
            "podman",
            "cni",
            "flannel",
            "vethernet",
        ],
    ) || has_substring_ci(
        name,
        &[
            "vmware",
            "virtualbox",
            "host-only",
            "hyper-v",
            "wsl",
            "npcap",
        ],
    )
}

fn is_tunnel_iface(name: &str) -> bool {
    has_prefix_ci(name, &["utun", "tun", "tap", "ppp", "ipsec", "gif", "stf"])
        || has_substring_ci(name, &["wintun", "clash", "mihomo"])
}

fn is_mesh_vpn_iface(name: &str) -> bool {
    has_prefix_ci(name, &["tailscale", "wg"])
}

/// 过滤明显不可跨设备直连的本机虚拟/内部接口（如企业代理 P2P `utun4`、macOS AirDrop `awdl0`），
/// 同时保留 Tailscale（`100.64.0.0/10` / IPv6 ULA）与 WireGuard（`wg*`）等合法组网虚拟接口。
fn should_exclude_iface(iface: &Interface) -> bool {
    if !iface.is_oper_up() || iface.is_loopback() || is_apple_internal_iface(&iface.name) {
        return true;
    }
    if iface.is_p2p
        && let IpAddr::V4(v4) = iface.ip()
    {
        return !is_cgnat(v4) && !is_mesh_vpn_iface(&iface.name);
    }
    false
}

/// 判断给定网卡是否为真实物理局域网/热点 IPv4 网卡（供同网段 UDP 多网卡绑定广播使用）。
pub(crate) fn is_physical_lan_v4_iface(iface: &Interface) -> bool {
    if should_exclude_iface(iface)
        || iface.is_p2p
        || is_tunnel_iface(&iface.name)
        || is_virtual_bridge_iface(&iface.name)
        || is_mesh_vpn_iface(&iface.name)
    {
        return false;
    }
    let IpAddr::V4(v4) = iface.ip() else {
        return false;
    };
    !is_fake_ip_tun(v4) && !is_cgnat(v4)
}

fn iface_lan_tier(iface: Option<&Interface>, ip: IpAddr) -> u8 {
    let base = ip_base_tier(ip);
    let Some(iface) = iface else {
        return base;
    };
    match ip {
        IpAddr::V4(v4) => {
            if is_fake_ip_tun(v4) {
                4
            } else if is_cgnat(v4) || is_mesh_vpn_iface(&iface.name) {
                2
            } else if iface.is_p2p || is_tunnel_iface(&iface.name) {
                4
            } else if is_virtual_bridge_iface(&iface.name) {
                3
            } else {
                base
            }
        }
        IpAddr::V6(_) => {
            if iface.is_p2p || is_tunnel_iface(&iface.name) || is_mesh_vpn_iface(&iface.name) {
                2
            } else if is_virtual_bridge_iface(&iface.name) {
                3
            } else {
                0
            }
        }
    }
}

fn collect_and_rank_lan_addrs(
    interfaces: &[Interface],
    include_v4: bool,
    include_v6: bool,
    port: u16,
    loopback: SocketAddr,
) -> Vec<String> {
    let mut found: Vec<(SocketAddr, u8)> = Vec::new();
    let mut routed = Vec::new();
    if include_v4 {
        collect_interface_candidates(interfaces, true, port, &mut found);
        routed.extend(probe_route_egress(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port,
            V4_PROBES,
        ));
    }
    if include_v6 {
        collect_interface_candidates(interfaces, false, port, &mut found);
        routed.extend(probe_route_egress(
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            port,
            V6_PROBES,
        ));
    }
    merge_routed_candidates(interfaces, &routed, &mut found);
    let preferred_egress: Vec<IpAddr> = routed.iter().map(SocketAddr::ip).collect();
    finalize_ranked_lan_addrs(found, &preferred_egress, loopback)
}

fn merge_routed_candidates(
    interfaces: &[Interface],
    routed: &[SocketAddr],
    found: &mut Vec<(SocketAddr, u8)>,
) {
    for candidate in routed {
        let matching: Vec<&Interface> = interfaces
            .iter()
            .filter(|i| i.ip() == candidate.ip())
            .collect();
        // 若该路由出口 IP 归属被明确排除的虚拟/代理 P2P 接口（如 utun4），禁止重新注入候选列表。
        if !matching.is_empty() && matching.iter().all(|i| should_exclude_iface(i)) {
            continue;
        }
        let tier = matching
            .iter()
            .filter(|i| !should_exclude_iface(i))
            .map(|i| iface_lan_tier(Some(i), candidate.ip()))
            .min()
            .unwrap_or_else(|| ip_base_tier(candidate.ip()));
        if let Some(slot) = found.iter_mut().find(|(addr, _)| addr == candidate) {
            slot.1 = slot.1.min(tier);
        } else {
            found.push((*candidate, tier));
        }
    }
}

/// 按优先级排序后共享 `MAX_PAIRING_LAN_ADDRS` 裁剪（保留前 `MAX - 1` 条高优地址 + 末尾回环），避免多网卡宿主机配对码超限自毁。
fn finalize_ranked_lan_addrs(
    mut found: Vec<(SocketAddr, u8)>,
    preferred_egress: &[IpAddr],
    loopback: SocketAddr,
) -> Vec<String> {
    found.sort_by_key(|(addr, tier)| {
        let egress_order = preferred_egress
            .iter()
            .position(|ip| *ip == addr.ip())
            .unwrap_or(usize::MAX);
        (*tier, egress_order)
    });
    found.truncate(MAX_PAIRING_LAN_ADDRS.saturating_sub(1));
    found.push((loopback, 0));
    found
        .into_iter()
        .map(|(addr, _)| addr.to_string())
        .collect()
}

/// 从网卡列表中收集活跃、非回环、同地址族且满足 `is_allowed_lan_addr` 的全部真实候选地址及优先级档位。
fn collect_interface_candidates(
    interfaces: &[Interface],
    is_ipv4: bool,
    port: u16,
    out: &mut Vec<(SocketAddr, u8)>,
) {
    for iface in interfaces {
        if should_exclude_iface(iface) || iface.ip().is_ipv4() != is_ipv4 {
            continue;
        }
        let candidate = SocketAddr::new(iface.ip(), port);
        if !is_allowed_lan_addr(candidate) {
            continue;
        }
        let tier = iface_lan_tier(Some(iface), candidate.ip());
        if let Some(slot) = out.iter_mut().find(|(addr, _)| *addr == candidate) {
            slot.1 = slot.1.min(tier);
        } else {
            out.push((candidate, tier));
        }
    }
}

#[cfg(test)]
fn finalize_lan_addrs(
    found: Vec<SocketAddr>,
    preferred_egress: &[IpAddr],
    loopback: SocketAddr,
) -> Vec<String> {
    let ranked = found
        .into_iter()
        .map(|addr| (addr, ip_base_tier(addr.ip())))
        .collect();
    finalize_ranked_lan_addrs(ranked, preferred_egress, loopback)
}

#[cfg(test)]
fn collect_interface_addrs(
    interfaces: &[Interface],
    is_ipv4: bool,
    port: u16,
    out: &mut Vec<SocketAddr>,
) {
    let mut pairs = Vec::new();
    collect_interface_candidates(interfaces, is_ipv4, port, &mut pairs);
    for (addr, _) in pairs {
        if !out.contains(&addr) {
            out.push(addr);
        }
    }
}

/// 借助零发包 `UdpSocket::connect` 查询系统路由表偏好的出口地址顺序。
fn probe_route_egress(bind_ip: IpAddr, port: u16, probes: &[&str]) -> Vec<SocketAddr> {
    let mut routed = Vec::new();
    for probe in probes {
        let Ok(socket) = UdpSocket::bind(SocketAddr::new(bind_ip, 0)) else {
            continue;
        };
        let Ok(mut local) = socket.connect(probe).and_then(|_| socket.local_addr()) else {
            continue;
        };
        local.set_port(port);
        if !local.ip().is_loopback() && is_allowed_lan_addr(local) && !routed.contains(&local) {
            routed.push(local);
        }
    }
    routed
}

#[cfg(test)]
fn rank_lan_addrs(addrs: &mut [SocketAddr], preferred_egress: &[IpAddr]) {
    addrs.sort_by_key(|addr| {
        let tier = ip_base_tier(addr.ip());
        let egress_order = preferred_egress
            .iter()
            .position(|ip| *ip == addr.ip())
            .unwrap_or(usize::MAX);
        (tier, egress_order)
    });
}

#[cfg(test)]
#[path = "addrs_tests.rs"]
mod tests;
