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
fn probe_ipv6_dual_stack() -> bool {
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

fn collect_and_rank_lan_addrs(
    interfaces: &[Interface],
    include_v4: bool,
    include_v6: bool,
    port: u16,
    loopback: SocketAddr,
) -> Vec<String> {
    let mut found = Vec::new();
    let mut routed = Vec::new();
    if include_v4 {
        collect_interface_addrs(interfaces, true, port, &mut found);
        routed.extend(probe_route_egress(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port,
            V4_PROBES,
        ));
    }
    if include_v6 {
        collect_interface_addrs(interfaces, false, port, &mut found);
        routed.extend(probe_route_egress(
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            port,
            V6_PROBES,
        ));
    }
    for candidate in &routed {
        if !found.contains(candidate) {
            found.push(*candidate);
        }
    }
    let preferred_egress: Vec<IpAddr> = routed.iter().map(SocketAddr::ip).collect();
    finalize_lan_addrs(found, &preferred_egress, loopback)
}

/// 按优先级排序后共享 `MAX_PAIRING_LAN_ADDRS` 裁剪（保留前 `MAX - 1` 条高优地址 + 末尾回环），避免多网卡宿主机配对码超限自毁。
fn finalize_lan_addrs(
    mut found: Vec<SocketAddr>,
    preferred_egress: &[IpAddr],
    loopback: SocketAddr,
) -> Vec<String> {
    rank_lan_addrs(&mut found, preferred_egress);
    found.truncate(MAX_PAIRING_LAN_ADDRS.saturating_sub(1));
    found.push(loopback);
    found.into_iter().map(|addr| addr.to_string()).collect()
}

/// 从网卡列表中收集活跃、非回环、同地址族且满足 `is_allowed_lan_addr` 的全部真实候选地址。
fn collect_interface_addrs(
    interfaces: &[Interface],
    is_ipv4: bool,
    port: u16,
    out: &mut Vec<SocketAddr>,
) {
    for iface in interfaces {
        if !iface.is_oper_up() || iface.is_loopback() || iface.ip().is_ipv4() != is_ipv4 {
            continue;
        }
        let candidate = SocketAddr::new(iface.ip(), port);
        if is_allowed_lan_addr(candidate) && !out.contains(&candidate) {
            out.push(candidate);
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

/// 物理 RFC1918 私网（优先默认路由主出口）排在 CGNAT/Tailscale 与 TUN 虚拟网卡之前。
fn rank_lan_addrs(addrs: &mut [SocketAddr], preferred_egress: &[IpAddr]) {
    addrs.sort_by_key(|addr| {
        let tier = match addr.ip() {
            IpAddr::V4(ip) => lan_priority(ip),
            IpAddr::V6(_) => 0,
        };
        let egress_order = preferred_egress
            .iter()
            .position(|ip| *ip == addr.ip())
            .unwrap_or(usize::MAX);
        (tier, egress_order)
    });
}

fn lan_priority(ip: Ipv4Addr) -> u8 {
    let [a, b, _, _] = ip.octets();
    // 198.18.0.0/15 常见于代理 TUN 虚拟网卡，排在最后。
    if a == 198 && (b == 18 || b == 19) {
        return 3;
    }
    // 100.64.0.0/10 常见于 Tailscale/CGNAT，次于物理私网。
    if a == 100 && (64..=127).contains(&b) {
        return 2;
    }
    // RFC 1918 私网（Wi-Fi / 热点 / 局域网）优先。
    if ip.is_private() {
        return 0;
    }
    1
}

#[cfg(test)]
mod tests {
    use if_addrs::{IfAddr, IfOperStatus, Ifv4Addr, Ifv6Addr};

    use super::*;
    use crate::crypto::NoiseKeypair;
    use crate::pairing::PairingPayload;

    fn mock_v4_iface(name: &str, ip: Ipv4Addr, oper_status: IfOperStatus) -> Interface {
        Interface {
            name: name.to_owned(),
            addr: IfAddr::V4(Ifv4Addr {
                ip,
                netmask: Ipv4Addr::new(255, 255, 255, 0),
                prefixlen: 24,
                broadcast: None,
            }),
            index: Some(1),
            oper_status,
            is_p2p: false,
            mac_addr: None,
            #[cfg(windows)]
            adapter_name: name.to_owned(),
        }
    }

    fn mock_v6_iface(name: &str, ip: Ipv6Addr, oper_status: IfOperStatus) -> Interface {
        Interface {
            name: name.to_owned(),
            addr: IfAddr::V6(Ifv6Addr {
                ip,
                netmask: Ipv6Addr::UNSPECIFIED,
                prefixlen: 64,
                broadcast: None,
            }),
            index: Some(2),
            oper_status,
            is_p2p: false,
            mac_addr: None,
            #[cfg(windows)]
            adapter_name: name.to_owned(),
        }
    }

    #[test]
    fn specific_addr_is_preserved() {
        assert_eq!(detect_lan_addrs("127.0.0.1:39771"), vec!["127.0.0.1:39771"]);
        assert_eq!(
            detect_lan_addrs("192.168.1.9:39771"),
            vec!["192.168.1.9:39771"]
        );
    }

    #[test]
    fn wildcard_addr_enumerates_active_interfaces_and_ends_with_loopback() {
        let addrs = detect_lan_addrs("0.0.0.0:39771");
        assert!(addrs.len() <= MAX_PAIRING_LAN_ADDRS);
        assert_eq!(addrs.last().map(String::as_str), Some("127.0.0.1:39771"));
        for (idx, item) in addrs.iter().enumerate() {
            let sock: SocketAddr = item.parse().expect("合法候选地址");
            assert!(sock.is_ipv4() && is_allowed_lan_addr(sock));
            assert_eq!(sock.port(), 39771);
            assert!(!addrs[..idx].contains(item), "候选地址不得重复: {item}");
        }
        if let Ok(interfaces) = if_addrs::get_if_addrs() {
            let mut active = Vec::new();
            collect_interface_addrs(&interfaces, true, 39771, &mut active);
            if active.len() < MAX_PAIRING_LAN_ADDRS {
                for expected in active {
                    assert!(
                        addrs.contains(&expected.to_string()),
                        "漏掉活跃局域网网卡地址: {expected}"
                    );
                }
            }
        }
    }

    #[test]
    fn wildcard_v6_respects_dual_stack_flag_and_v6only_stays_v6() {
        // v6-only 模式仅枚举 IPv6 候选。
        let v6_only = detect_lan_addrs_inner("[::]:39771", false);
        assert!(v6_only.len() <= MAX_PAIRING_LAN_ADDRS);
        assert_eq!(v6_only.last().map(String::as_str), Some("[::1]:39771"));
        for addr in &v6_only {
            let addr: SocketAddr = addr.parse().expect("候选地址");
            assert!(addr.is_ipv6() && is_allowed_lan_addr(addr));
            assert_eq!(addr.port(), 39771);
        }
        // 双栈模式同时枚举 IPv4 私网与 IPv6 ULA 候选，且默认 detect_lan_addrs 与系统 IPV6_V6ONLY 一致。
        let dual = detect_lan_addrs_inner("[::]:39771", true);
        assert!(dual.len() <= MAX_PAIRING_LAN_ADDRS);
        assert_eq!(dual.last().map(String::as_str), Some("[::1]:39771"));
        for addr in &dual {
            let addr: SocketAddr = addr.parse().expect("双栈候选地址");
            assert!(is_allowed_lan_addr(addr));
            assert_eq!(addr.port(), 39771);
        }
        if let Ok(interfaces) = if_addrs::get_if_addrs() {
            let mut active_v4 = Vec::new();
            let mut active_v6 = Vec::new();
            collect_interface_addrs(&interfaces, true, 39771, &mut active_v4);
            collect_interface_addrs(&interfaces, false, 39771, &mut active_v6);
            if active_v4.len() + active_v6.len() < MAX_PAIRING_LAN_ADDRS {
                for expected in active_v4.into_iter().chain(active_v6) {
                    assert!(
                        dual.contains(&expected.to_string()),
                        "双栈模式漏掉活跃网卡地址: {expected}"
                    );
                }
            }
        }
        // 使用模拟网卡确定性覆盖仅 IPv4 私网 + IPv6 ULA 双栈枚举场景。
        let ula: Ipv6Addr = "fd12:3456::9".parse().expect("ula");
        let mock = vec![
            mock_v4_iface("en0", Ipv4Addr::new(192, 168, 31, 158), IfOperStatus::Up),
            mock_v6_iface("utun-v6", ula, IfOperStatus::Up),
        ];
        let v6_lo = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 39771);
        let mut dual_found = Vec::new();
        collect_interface_addrs(&mock, true, 39771, &mut dual_found);
        collect_interface_addrs(&mock, false, 39771, &mut dual_found);
        let dual_res = finalize_lan_addrs(dual_found, &[], v6_lo);
        assert!(dual_res.contains(&"192.168.31.158:39771".to_owned()));
        assert!(dual_res.contains(&format!("[{ula}]:39771")));
        assert_eq!(dual_res.last().map(String::as_str), Some("[::1]:39771"));

        let mut v6_only_found = Vec::new();
        collect_interface_addrs(&mock, false, 39771, &mut v6_only_found);
        let v6_only_res = finalize_lan_addrs(v6_only_found, &[], v6_lo);
        assert!(!v6_only_res.contains(&"192.168.31.158:39771".to_owned()));
        assert!(v6_only_res.contains(&format!("[{ula}]:39771")));

        for bad in ["8.8.8.8:80", "[fd00::1%2]:80", "[::]:0", "bad"] {
            assert!(detect_lan_addrs(bad).is_empty());
        }
    }

    #[test]
    fn collect_interface_addrs_filters_inactive_loopback_wrong_family_and_public_ips() {
        let ula: Ipv6Addr = "fd12:3456::9".parse().expect("ula");
        let link_local_v6: Ipv6Addr = "fe80::1".parse().expect("ll v6");
        let interfaces = vec![
            mock_v4_iface("en0", Ipv4Addr::new(192, 168, 31, 158), IfOperStatus::Up),
            mock_v4_iface(
                "en0-dup",
                Ipv4Addr::new(192, 168, 31, 158),
                IfOperStatus::Up,
            ),
            mock_v4_iface(
                "en1-down",
                Ipv4Addr::new(192, 168, 2, 10),
                IfOperStatus::Down,
            ),
            mock_v4_iface("lo0", Ipv4Addr::LOCALHOST, IfOperStatus::Up),
            mock_v4_iface("apipa", Ipv4Addr::new(169, 254, 1, 9), IfOperStatus::Up),
            mock_v4_iface("wan", Ipv4Addr::new(8, 8, 8, 8), IfOperStatus::Up),
            mock_v4_iface("tailscale0", Ipv4Addr::new(100, 90, 1, 2), IfOperStatus::Up),
            mock_v4_iface("utun4", Ipv4Addr::new(198, 18, 0, 1), IfOperStatus::Up),
            mock_v6_iface("utun-v6", ula, IfOperStatus::Up),
            mock_v6_iface("ll-v6", link_local_v6, IfOperStatus::Up),
        ];

        let mut v4_out = Vec::new();
        collect_interface_addrs(&interfaces, true, 39771, &mut v4_out);
        assert_eq!(
            v4_out,
            vec![
                SocketAddr::new(Ipv4Addr::new(192, 168, 31, 158).into(), 39771),
                SocketAddr::new(Ipv4Addr::new(100, 90, 1, 2).into(), 39771),
                SocketAddr::new(Ipv4Addr::new(198, 18, 0, 1).into(), 39771),
            ]
        );

        let mut v6_out = Vec::new();
        collect_interface_addrs(&interfaces, false, 39771, &mut v6_out);
        assert_eq!(v6_out, vec![SocketAddr::new(ula.into(), 39771)]);
    }

    #[test]
    fn rfc1918_primary_egress_ranks_first_and_beats_cgnat_and_tun_even_under_tun_hijack() {
        assert!(!is_allowed_lan_addr(SocketAddr::new(
            Ipv4Addr::new(169, 254, 1, 9).into(),
            39771,
        )));

        // 1. 多私网网卡（Docker + 虚拟机 + 物理 Wi-Fi 主出口）+ CGNAT + TUN：主出口私网排第一。
        let wifi = IpAddr::V4(Ipv4Addr::new(192, 168, 31, 158));
        let docker = IpAddr::V4(Ipv4Addr::new(172, 17, 0, 1));
        let vmnet = IpAddr::V4(Ipv4Addr::new(10, 211, 55, 2));
        let cgnat = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 2));
        let tun = IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1));
        let mut candidates = [tun, docker, cgnat, vmnet, wifi].map(|ip| SocketAddr::new(ip, 39771));
        rank_lan_addrs(&mut candidates, &[wifi]);
        assert_eq!(candidates[0].ip(), wifi);
        assert_eq!(candidates[1].ip(), docker);
        assert_eq!(candidates[2].ip(), vmnet);
        assert_eq!(candidates[3].ip(), cgnat);
        assert_eq!(candidates[4].ip(), tun);

        // 2. TUN 劫持默认路由（默认出口为 198.18.0.1）时，未命中硬编码探测的物理路由器网段 192.168.31.x 仍排在 CGNAT 与 TUN 之前。
        let mut hijacked = [tun, cgnat, wifi].map(|ip| SocketAddr::new(ip, 39771));
        rank_lan_addrs(&mut hijacked, &[tun]);
        assert_eq!(hijacked[0].ip(), wifi);
        assert_eq!(hijacked[1].ip(), cgnat);
        assert_eq!(hijacked[2].ip(), tun);
    }

    #[test]
    fn finalize_caps_over_twenty_interfaces_to_pairing_limit_preserving_primary_and_loopback() {
        let mut many = Vec::new();
        // 先放低优 TUN 与 CGNAT，再放 16 个 RFC1918 私网，模拟多容器/虚拟机宿主机（共 24 条）
        for i in 1..=4 {
            many.push(SocketAddr::new(Ipv4Addr::new(198, 18, 0, i).into(), 39771));
        }
        for i in 1..=4 {
            many.push(SocketAddr::new(Ipv4Addr::new(100, 64, 0, i).into(), 39771));
        }
        for i in 1..=16 {
            many.push(SocketAddr::new(Ipv4Addr::new(172, 17, 0, i).into(), 39771));
        }
        let primary = IpAddr::V4(Ipv4Addr::new(172, 17, 0, 16));
        let loopback = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 39771);

        let capped = finalize_lan_addrs(many, &[primary], loopback);
        assert_eq!(capped.len(), MAX_PAIRING_LAN_ADDRS);
        assert_eq!(capped[0], "172.17.0.16:39771");
        assert_eq!(capped.last().map(String::as_str), Some("127.0.0.1:39771"));
        assert!(
            capped
                .iter()
                .all(|a| !a.starts_with("198.18.") && !a.starts_with("100.64.")),
            "超限时应优先裁掉低优 TUN/CGNAT 虚拟地址"
        );

        // 裁剪后的列表可直接生成并解码合法配对码，不会再超限自毁
        let kp = NoiseKeypair::generate().expect("kp");
        let payload = PairingPayload {
            version: 1,
            node_id: "node-multi-nic".into(),
            name: "MultiNIC".into(),
            lan_addrs: capped,
            relay_url: None,
            hub_pub_key: kp.public_base64(),
            secret: "once-secret".into(),
            expires_at: 1_900_000_000,
        };
        let code = payload.encode().expect("裁剪后配对码必须编码成功");
        assert_eq!(
            PairingPayload::decode(&code).expect("裁剪后配对码必须解码成功"),
            payload
        );
    }
}
