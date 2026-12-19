//! 局域网可用接入地址探测（零外部依赖，零发包）。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

use super::is_allowed_lan_addr;

/// 路由表探测目标：覆盖公网默认出口与常见局域网/热点私网段（UDP `connect` 不发包）。
const V4_PROBES: &[&str] = &[
    "223.5.5.5:53",
    "8.8.8.8:53",
    "192.0.2.1:80",
    "192.168.1.1:80",
    "192.168.0.1:80",
    "172.20.10.1:80",
    "10.0.0.1:80",
];

const V6_PROBES: &[&str] = &["[fd00::1]:80", "[fc00::1]:80", "[2001:db8::1]:80"];

/// 通配监听只探测同族出口，最后追加同族回环；具体地址也须能通过配对解码校验。
pub fn detect_lan_addrs(listen_addr: &str) -> Vec<String> {
    let Ok(addr) = listen_addr.parse::<SocketAddr>() else {
        return Vec::new();
    };
    if !addr.ip().is_unspecified() {
        return is_allowed_lan_addr(addr)
            .then(|| addr.to_string())
            .into_iter()
            .collect();
    }
    let (probes, loopback_ip) = if addr.is_ipv4() {
        (V4_PROBES, IpAddr::V4(Ipv4Addr::LOCALHOST))
    } else {
        (V6_PROBES, IpAddr::V6(Ipv6Addr::LOCALHOST))
    };
    let mut loopback = addr;
    loopback.set_ip(loopback_ip);
    if !is_allowed_lan_addr(loopback) {
        return Vec::new();
    }
    let mut found = Vec::new();
    for probe in probes {
        let Ok(socket) = UdpSocket::bind(SocketAddr::new(addr.ip(), 0)) else {
            continue;
        };
        let Ok(mut local) = socket.connect(probe).and_then(|_| socket.local_addr()) else {
            continue;
        };
        local.set_port(addr.port());
        if !local.ip().is_loopback() && is_allowed_lan_addr(local) && !found.contains(&local) {
            found.push(local);
        }
    }
    rank_lan_addrs(&mut found);
    found.push(loopback);
    found.into_iter().map(|addr| addr.to_string()).collect()
}

/// 真实局域网地址优先于 VPN 虚拟网卡。
fn rank_lan_addrs(addrs: &mut [SocketAddr]) {
    addrs.sort_by_key(|addr| match addr.ip() {
        IpAddr::V4(ip) => lan_priority(ip),
        IpAddr::V6(_) => 0,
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
    use super::*;

    #[test]
    fn specific_addr_is_preserved() {
        assert_eq!(detect_lan_addrs("127.0.0.1:39771"), vec!["127.0.0.1:39771"]);
        assert_eq!(
            detect_lan_addrs("192.168.1.9:39771"),
            vec!["192.168.1.9:39771"]
        );
    }

    #[test]
    fn wildcard_addr_always_includes_loopback_fallback() {
        let addrs = detect_lan_addrs("0.0.0.0:39771");
        assert!(addrs.iter().any(|a| a == "127.0.0.1:39771"));
        assert!(addrs.iter().all(|a| a.ends_with(":39771")));
    }

    #[test]
    fn wildcard_v6_only_advertises_valid_v6_candidates() {
        let addrs = detect_lan_addrs("[::]:39771");
        assert_eq!(addrs.last().map(String::as_str), Some("[::1]:39771"));
        for addr in addrs {
            let addr: SocketAddr = addr.parse().expect("候选地址");
            assert!(addr.is_ipv6() && is_allowed_lan_addr(addr));
            assert_eq!(addr.port(), 39771);
        }
        for bad in ["8.8.8.8:80", "[fd00::1%2]:80", "[::]:0", "bad"] {
            assert!(detect_lan_addrs(bad).is_empty());
        }
    }

    #[test]
    fn rfc1918_lan_ip_ranks_before_tun_and_cgnat() {
        assert!(!is_allowed_lan_addr(SocketAddr::new(
            Ipv4Addr::new(169, 254, 1, 9).into(),
            39771,
        )));
        let mut ranked = [
            Ipv4Addr::new(198, 18, 0, 1),
            Ipv4Addr::new(100, 64, 0, 2),
            Ipv4Addr::new(10, 162, 127, 43),
        ]
        .map(|ip| SocketAddr::new(ip.into(), 39771));
        rank_lan_addrs(&mut ranked);
        assert_eq!(ranked[0].ip(), Ipv4Addr::new(10, 162, 127, 43));
        assert_eq!(ranked[1].ip(), Ipv4Addr::new(100, 64, 0, 2));
        assert_eq!(ranked[2].ip(), Ipv4Addr::new(198, 18, 0, 1));
    }
}
