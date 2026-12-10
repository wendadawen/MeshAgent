//! 局域网可用接入地址探测（零外部依赖，零发包）。

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

/// 路由表探测目标：覆盖公网默认出口与常见局域网/热点私网段（UDP `connect` 不发包）。
const PROBE_TARGETS: &[&str] = &[
    "223.5.5.5:53",
    "8.8.8.8:53",
    "192.0.2.1:80",
    "192.168.1.1:80",
    "192.168.0.1:80",
    "172.20.10.1:80",
    "10.0.0.1:80",
];

/// 根据实际监听地址推导写入配对码的局域网候选地址列表。
///
/// - 绑定在通配地址（`0.0.0.0:port` / `[::]:port`）时，优先返回真实局域网 IPv4，其次虚拟/隧道 IP，最后 `127.0.0.1`。
/// - 绑定在具体地址时直接返回该地址。
pub fn detect_lan_addrs(listen_addr: &str) -> Vec<String> {
    let Ok(sock) = listen_addr.parse::<SocketAddr>() else {
        return vec![listen_addr.to_string()];
    };
    if !sock.ip().is_unspecified() {
        return vec![sock.to_string()];
    }
    let port = sock.port();
    let ips = rank_lan_ipv4s(probe_local_ipv4s());
    let mut addrs: Vec<String> = ips.into_iter().map(|ip| format!("{ip}:{port}")).collect();
    addrs.push(format!("127.0.0.1:{port}"));
    addrs
}

/// 利用操作系统路由表收集本机非回环出口 IPv4（不产生实际网络流量）。
fn probe_local_ipv4s() -> Vec<Ipv4Addr> {
    let mut found = Vec::new();
    for probe in PROBE_TARGETS {
        let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if socket.connect(probe).is_err() {
            continue;
        }
        let Ok(local) = socket.local_addr() else {
            continue;
        };
        let IpAddr::V4(ip) = local.ip() else {
            continue;
        };
        let [a, b, _, _] = ip.octets();
        let allowed_lan = ip.is_private()
            || (a == 100 && (64..=127).contains(&b))
            || (a == 198 && (b == 18 || b == 19));
        if !allowed_lan || found.contains(&ip) {
            continue;
        }
        found.push(ip);
    }
    found
}

/// 将候选 IPv4 按局域网可达优先级排序，避免 VPN 虚拟网卡地址排在真实 Wi-Fi/热点之前。
fn rank_lan_ipv4s(mut ips: Vec<Ipv4Addr>) -> Vec<Ipv4Addr> {
    ips.sort_by_key(|ip| lan_priority(*ip));
    ips
}

fn lan_priority(ip: Ipv4Addr) -> u8 {
    let [a, b, _, _] = ip.octets();
    // 198.18.0.0/15 常见于代理 TUN 虚拟网卡，169.254.0.0/16 为链路本地地址，排在最后。
    if (a == 198 && (b == 18 || b == 19)) || ip.is_link_local() {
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
    fn rfc1918_lan_ip_ranks_before_tun_and_cgnat() {
        let ranked = rank_lan_ipv4s(vec![
            Ipv4Addr::new(198, 18, 0, 1),
            Ipv4Addr::new(100, 64, 0, 2),
            Ipv4Addr::new(10, 162, 127, 43),
            Ipv4Addr::new(169, 254, 1, 9),
        ]);
        assert_eq!(ranked[0], Ipv4Addr::new(10, 162, 127, 43));
        assert_eq!(ranked[1], Ipv4Addr::new(100, 64, 0, 2));
    }
}
