use super::*;

#[test]
fn normalizes_valid_https_mirror_and_rejects_invalid_and_ssrf_ranges() {
    assert_eq!(
        normalize_mirror_prefix(" https://mirror.example.com "),
        Some("https://mirror.example.com/".into())
    );
    assert_eq!(normalize_mirror_prefix("http://insecure.example.com"), None);
    assert_eq!(normalize_mirror_prefix("https://user:pw@example.com"), None);
    assert_eq!(normalize_mirror_prefix("https://example.com?a=1"), None);
    assert_eq!(
        normalize_mirror_prefix("https://mirror.example.com:0/"),
        None
    );
    assert_eq!(
        normalize_mirror_prefix("https://mirror.example.com:0/prefix"),
        None
    );
    assert_eq!(
        normalize_mirror_prefix("https://mirror.example.com:8443"),
        Some("https://mirror.example.com:8443/".into())
    );
    // 公网 6to4、NAT64 与 RFC 2765 映射公网 IPv4 应允许通过。
    assert!(normalize_mirror_prefix("https://[64:ff9b::1.1.1.1]/").is_some());
    assert!(normalize_mirror_prefix("https://[2002:0101:0101::1]/").is_some());
    assert!(normalize_mirror_prefix("https://[::ffff:0:1.1.1.1]/").is_some());

    // 拒绝路径穿越、编码伪装、保留/文档/私网 IPv4 与 NAT64/6to4/Teredo 内嵌私网 IPv6。
    let huge_url = format!("https://mirror.example.com/{}", "a".repeat(256 * 1024));
    for rejected in [
        "https://mirror.example.com/%2e%2e/",
        "https://mirror.example.com/%252e%252e/",
        "https://mirror.example.com/a%252fb/",
        "https://mirror.example.com/a%255cb/",
        "https://mirror.example.com/a%0d%0ab/",
        "https://mirror.example.com/a%00b/",
        "https://mirror.example.com/a%3fb/",
        "https://mirror.example.com/a%23b/",
        "https://mirror.example.com/a%7fb/",
        "https://mirror.example.com/a%e2%80%aeb/",
        "https://mirror.example.com/a%c0%afb/",
        "https://mirror.example.com/a//b/",
        "https://mirror.example.com/CON/",
        "https://mirror.example.com/foo./",
        "https://127.0.0.1/",
        "https://localhost/",
        "https://sub.localhost/",
        "https://[::1]/",
        "https://2130706433/",
        "https://0x7f000001/",
        "https://0.0.0.0/",
        "https://0.1.2.3/",
        "https://240.0.0.1/",
        "https://255.255.255.255/",
        "https://192.0.0.1/",
        "https://192.0.2.1/",
        "https://198.18.0.1/",
        "https://198.51.100.1/",
        "https://203.0.113.1/",
        "https://[::]/",
        "https://[::ffff:127.0.0.1]/",
        "https://[::ffff:0:127.0.0.1]/",
        "https://[::ffff:0:10.0.0.1]/",
        "https://[::127.0.0.1]/",
        "https://[::ffff:169.254.169.254]/",
        "https://[fec0::1]/",
        "https://[feff::1]/",
        "https://[64:ff9b::127.0.0.1]/",
        "https://[64:ff9b::10.0.0.1]/",
        "https://[64:ff9b:1::1]/",
        "https://[2002:7f00:0001::1]/",
        "https://[2002:c0a8:0101::1]/",
        // Teredo 客户端取反后为 127.0.0.1（~0x7f000001 = 0x80ff_fffe）。
        "https://[2001:0000:0101:0101:8000:63bf:80ff:fffe]/",
        // Teredo 服务端为 10.0.0.1。
        "https://[2001:0000:0a00:0001:8000:63bf:fefe:fefe]/",
        "https://[2001:db8::1]/",
        "https://169.254.169.254/",
        "https://metadata.google.internal/",
        "https://10.0.0.1/",
        "https://192.168.1.1/",
        "https://100.100.100.200/",
        "https://[fe80::1]/",
        "https://[fc00::1]/",
        huge_url.as_str(),
    ] {
        assert_eq!(
            normalize_mirror_prefix(rejected),
            None,
            "必须拒绝不安全镜像前缀: {}",
            &rejected[..rejected.len().min(120)]
        );
    }
}

#[test]
fn system_proxy_defers_no_proxy_to_client_rejects_port_zero_and_refuses_socks_downgrade() {
    // 拒绝 :0 端口代理。
    assert_eq!(resolve_system_proxy(&[Some("http://127.0.0.1:0")]), None);
    // HTTPS_PROXY=socks5:// 时严禁静默降级至 HTTP_PROXY。
    assert_eq!(
        resolve_system_proxy(&[
            Some("socks5://127.0.0.1:1080"),
            Some("http://127.0.0.1:8080"),
        ]),
        None
    );
    // 高优先级为空时仍正常读取低优先级 HTTP_PROXY（NO_PROXY 交由 reqwest::Proxy::no_proxy 按真实目标判定）。
    assert_eq!(
        resolve_system_proxy(&[None, Some("   "), Some("http://127.0.0.1:8080")]),
        Some(Url::parse("http://127.0.0.1:8080").unwrap())
    );
}
