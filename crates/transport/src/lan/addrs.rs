//! 局域网可用接入地址探测（零外部依赖，零发包）。

use std::net::{IpAddr, SocketAddr, UdpSocket};

/// 根据实际监听地址推导写入配对码的局域网候选地址列表。
///
/// - 绑定在通配地址（`0.0.0.0:port` / `[::]:port`）时，优先返回本机主局域网 IPv4，其次 `127.0.0.1`。
/// - 绑定在具体地址时直接返回该地址。
pub fn detect_lan_addrs(listen_addr: &str) -> Vec<String> {
    let Ok(sock) = listen_addr.parse::<SocketAddr>() else {
        return vec![listen_addr.to_string()];
    };
    if !sock.ip().is_unspecified() {
        return vec![sock.to_string()];
    }
    let port = sock.port();
    let mut addrs = Vec::with_capacity(2);
    if let Some(lan_ip) = primary_lan_ipv4() {
        addrs.push(format!("{lan_ip}:{port}"));
    }
    addrs.push(format!("127.0.0.1:{port}"));
    addrs
}

/// 利用操作系统路由表查询本机默认出口局域网 IPv4（UDP `connect` 不发送任何网络包）。
fn primary_lan_ipv4() -> Option<IpAddr> {
    for probe in ["223.5.5.5:53", "8.8.8.8:53", "192.0.2.1:80"] {
        let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if socket.connect(probe).is_err() {
            continue;
        }
        if let Ok(local) = socket.local_addr()
            && local.ip().is_ipv4()
            && !local.ip().is_loopback()
            && !local.ip().is_unspecified()
        {
            return Some(local.ip());
        }
    }
    None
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
}
