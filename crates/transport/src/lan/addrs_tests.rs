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
    let v6_only = detect_lan_addrs_inner("[::]:39771", false);
    assert!(v6_only.len() <= MAX_PAIRING_LAN_ADDRS);
    assert_eq!(v6_only.last().map(String::as_str), Some("[::1]:39771"));
    for addr in &v6_only {
        let addr: SocketAddr = addr.parse().expect("候选地址");
        assert!(addr.is_ipv6() && is_allowed_lan_addr(addr));
        assert_eq!(addr.port(), 39771);
    }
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

    let mut hijacked = [tun, cgnat, wifi].map(|ip| SocketAddr::new(ip, 39771));
    rank_lan_addrs(&mut hijacked, &[tun]);
    assert_eq!(hijacked[0].ip(), wifi);
    assert_eq!(hijacked[1].ip(), cgnat);
    assert_eq!(hijacked[2].ip(), tun);
}

#[test]
fn finalize_caps_over_twenty_interfaces_to_pairing_limit_preserving_primary_and_loopback() {
    let mut many = Vec::new();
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

#[test]
fn p2p_proxy_tun_and_apple_internal_excluded_while_physical_and_tailscale_preserved() {
    let mut p2p_proxy = mock_v4_iface("utun4", Ipv4Addr::new(192, 168, 255, 10), IfOperStatus::Up);
    p2p_proxy.is_p2p = true;
    let mut tailscale = mock_v4_iface("utun5", Ipv4Addr::new(100, 88, 1, 2), IfOperStatus::Up);
    tailscale.is_p2p = true;
    let awdl = mock_v4_iface("awdl0", Ipv4Addr::new(192, 168, 88, 1), IfOperStatus::Up);
    let docker = mock_v4_iface("docker0", Ipv4Addr::new(172, 17, 0, 1), IfOperStatus::Up);
    let wifi = mock_v4_iface("en0", Ipv4Addr::new(192, 168, 0, 101), IfOperStatus::Up);
    let interfaces = vec![p2p_proxy, awdl, docker, tailscale, wifi];

    let mut found = Vec::new();
    collect_interface_candidates(&interfaces, true, 39771, &mut found);
    let routed = vec![
        SocketAddr::from(([192, 168, 255, 10], 39771)),
        SocketAddr::from(([172, 17, 0, 1], 39771)),
    ];
    merge_routed_candidates(&interfaces, &routed, &mut found);
    let loopback = SocketAddr::from(([127, 0, 0, 1], 39771));
    let res = finalize_ranked_lan_addrs(
        found,
        &[
            IpAddr::V4(Ipv4Addr::new(192, 168, 255, 10)),
            IpAddr::V4(Ipv4Addr::new(172, 17, 0, 1)),
        ],
        loopback,
    );
    assert_eq!(
        res,
        vec![
            "192.168.0.101:39771",
            "100.88.1.2:39771",
            "172.17.0.1:39771",
            "127.0.0.1:39771",
        ]
    );
    assert!(!is_physical_lan_v4_iface(&interfaces[0]));
    assert!(!is_physical_lan_v4_iface(&interfaces[2]));
    assert!(!is_physical_lan_v4_iface(&interfaces[3]));
    assert!(is_physical_lan_v4_iface(&interfaces[4]));
}

#[test]
fn apple_hotspot_bridge_stays_primary_while_windows_virtual_adapters_demoted() {
    let hotspot = mock_v4_iface("bridge100", Ipv4Addr::new(192, 168, 2, 1), IfOperStatus::Up);
    let vmware = mock_v4_iface(
        "VMware Network Adapter VMnet8",
        Ipv4Addr::new(192, 168, 128, 1),
        IfOperStatus::Up,
    );
    let vbox = mock_v4_iface(
        "VirtualBox Host-Only Network",
        Ipv4Addr::new(192, 168, 56, 1),
        IfOperStatus::Up,
    );
    let wsl = mock_v4_iface(
        "vEthernet (WSL)",
        Ipv4Addr::new(172, 24, 0, 1),
        IfOperStatus::Up,
    );
    let clash = mock_v4_iface(
        "Clash Meta",
        Ipv4Addr::new(192, 168, 77, 1),
        IfOperStatus::Up,
    );
    let interfaces = vec![vmware, vbox, wsl, clash, hotspot];

    assert!(is_physical_lan_v4_iface(&interfaces[4]));
    for virt in &interfaces[..4] {
        assert!(
            !is_physical_lan_v4_iface(virt),
            "虚拟网卡不应参与物理局域网多网卡 UDP 广播: {}",
            virt.name
        );
    }

    let mut found = Vec::new();
    collect_interface_candidates(&interfaces, true, 39771, &mut found);
    let res = finalize_ranked_lan_addrs(found, &[], SocketAddr::from(([127, 0, 0, 1], 39771)));
    assert_eq!(res[0], "192.168.2.1:39771");
    assert_eq!(res.last().map(String::as_str), Some("127.0.0.1:39771"));
}
