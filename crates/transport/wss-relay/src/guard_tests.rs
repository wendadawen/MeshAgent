//! 反代真实 IP 解析、可信头隔离、预读流释放与可信代理 IPv4-mapped IPv6 归一化单元测试。

use std::net::{IpAddr, Ipv4Addr};

use tokio::io::AsyncReadExt;
use tokio_tungstenite::tungstenite::handshake::server::Request;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use super::*;

fn build_request(headers: &[(&str, &[u8])]) -> Request {
    let mut builder = Request::builder().uri("ws://relay.example.com/link?node_id=n1");
    for (name, val) in headers {
        builder = builder.header(*name, HeaderValue::from_bytes(val).expect("header value"));
    }
    builder.body(()).expect("request")
}

#[test]
fn xff_reverse_walks_trusted_proxies_and_aborts_on_first_invalid_entry() {
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let proxy: IpAddr = "10.0.0.2".parse().expect("proxy");
    let client: IpAddr = "203.0.113.9".parse().expect("client");

    // 1. 正常多层反代链：剥离右侧可信反代，命中最近不可信真实客户端 IP
    let req = build_request(&[("x-forwarded-for", b"198.51.100.1, 203.0.113.9, 10.0.0.2")]);
    assert_eq!(
        resolve_client_ip(loopback, &req, &[proxy], ClientIpHeader::XForwardedFor),
        client
    );

    // 2. 末尾出现非法项时立即终止并回退 peer_ip，绝不继续向左读取攻击者伪造 IP，也不回退 X-Real-IP
    let bad_tail = build_request(&[
        ("x-forwarded-for", b"198.51.100.1, unknown"),
        ("x-real-ip", b"198.51.100.99"),
    ]);
    assert_eq!(
        resolve_client_ip(loopback, &bad_tail, &[proxy], ClientIpHeader::XForwardedFor),
        loopback
    );

    // 3. 剥离右侧可信反代后遇到空项或非法项，同样立即终止回退 peer_ip
    let bad_after_proxy = build_request(&[("x-forwarded-for", b"198.51.100.1, , 10.0.0.2")]);
    assert_eq!(
        resolve_client_ip(
            loopback,
            &bad_after_proxy,
            &[proxy],
            ClientIpHeader::XForwardedFor
        ),
        loopback
    );

    // 4. 含非法 UTF-8 字节的 XFF 头不得回退到可伪造的 X-Real-IP
    let non_utf8 = build_request(&[
        ("x-forwarded-for", b"198.51.100.1, \x80"),
        ("x-real-ip", b"198.51.100.7"),
    ]);
    assert_eq!(
        resolve_client_ip(loopback, &non_utf8, &[proxy], ClientIpHeader::XForwardedFor),
        loopback
    );

    // 5. 多行 XFF 头逆序解析：后一行存在非法项时立即终止回退 peer_ip
    let multi_hdr = build_request(&[
        ("x-forwarded-for", b"198.51.100.1"),
        ("x-forwarded-for", b"not-an-ip"),
    ]);
    assert_eq!(
        resolve_client_ip(
            loopback,
            &multi_hdr,
            &[proxy],
            ClientIpHeader::XForwardedFor
        ),
        loopback
    );

    // 6. XFF 模式下缺少 X-Forwarded-For 时绝不隐式回退 X-Real-IP
    let only_real = build_request(&[("x-real-ip", b"198.51.100.55")]);
    assert_eq!(
        resolve_client_ip(
            loopback,
            &only_real,
            &[proxy],
            ClientIpHeader::XForwardedFor
        ),
        loopback
    );
}

#[test]
fn client_ip_header_modes_prevent_spoofed_xff_and_default_to_peer() {
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let proxy: IpAddr = "10.0.0.2".parse().expect("proxy");
    let real_client: IpAddr = "203.0.113.42".parse().expect("real client");

    // 1. 默认 Peer 模式保守忽略一切转发头（即便来路为回环或可信代理）
    assert_eq!(ClientIpHeader::default(), ClientIpHeader::Peer);
    let spoofed = build_request(&[
        ("x-forwarded-for", b"198.51.100.1"),
        ("x-real-ip", b"203.0.113.42"),
    ]);
    assert_eq!(
        resolve_client_ip(loopback, &spoofed, &[proxy], ClientIpHeader::Peer),
        loopback
    );

    // 2. XRealIp 模式仅信 X-Real-IP，反代只设 X-Real-IP 时客户端伪造的 X-Forwarded-For 彻底失效
    assert_eq!(
        resolve_client_ip(loopback, &spoofed, &[proxy], ClientIpHeader::XRealIp),
        real_client
    );

    // 3. XRealIp 模式仅看最后一个头；若末头非法或指向可信代理，直接回退 peer_ip，不回退到前面的伪造头
    let multi_real = build_request(&[("x-real-ip", b"198.51.100.88"), ("x-real-ip", b"10.0.0.2")]);
    assert_eq!(
        resolve_client_ip(loopback, &multi_real, &[proxy], ClientIpHeader::XRealIp),
        loopback
    );

    // 4. 环境变量解析严格校验
    assert_eq!(
        ClientIpHeader::parse("").expect("empty"),
        ClientIpHeader::Peer
    );
    assert_eq!(
        ClientIpHeader::parse("PEER").expect("peer"),
        ClientIpHeader::Peer
    );
    assert_eq!(
        ClientIpHeader::parse("X-Forwarded-For").expect("xff"),
        ClientIpHeader::XForwardedFor
    );
    assert_eq!(
        ClientIpHeader::parse("x-real-ip").expect("x-real-ip"),
        ClientIpHeader::XRealIp
    );
    assert!(ClientIpHeader::parse("forwarded").is_err());
}

#[test]
fn trusted_proxies_and_peer_ip_unmap_ipv4_consistently() {
    let mapped_proxy: IpAddr = "::ffff:10.0.0.2".parse().expect("mapped proxy");
    let v4_proxy: IpAddr = "10.0.0.2".parse().expect("v4 proxy");
    let mapped_client: IpAddr = "::ffff:203.0.113.5".parse().expect("mapped client");
    let v4_client: IpAddr = "203.0.113.5".parse().expect("v4 client");

    let req = build_request(&[(
        "x-forwarded-for",
        format!("{mapped_client}, {mapped_proxy}").as_bytes(),
    )]);
    assert_eq!(
        resolve_client_ip(
            v4_proxy,
            &req,
            &[mapped_proxy],
            ClientIpHeader::XForwardedFor
        ),
        v4_client
    );
    assert_eq!(
        resolve_client_ip(
            mapped_proxy,
            &req,
            &[v4_proxy],
            ClientIpHeader::XForwardedFor
        ),
        v4_client
    );

    // 非可信直连客户端伪造 XFF / X-Real-IP 一律忽略并返回 unmap 后的 peer_ip
    let direct_req = build_request(&[
        ("x-forwarded-for", b"198.51.100.8"),
        ("x-real-ip", b"198.51.100.9"),
    ]);
    for mode in [
        ClientIpHeader::Peer,
        ClientIpHeader::XForwardedFor,
        ClientIpHeader::XRealIp,
    ] {
        assert_eq!(
            resolve_client_ip(mapped_client, &direct_req, &[mapped_proxy], mode),
            v4_client
        );
    }

    // try_enter_raw_handshake 同样对 trusted_proxies 与 peer_ip 统一执行 unmap_ipv4 豁免
    let guard = Arc::new(IpGuard::default());
    assert!(
        guard
            .try_enter_raw_handshake(v4_proxy, &[mapped_proxy])
            .expect("trusted proxy exempted")
            .is_none()
    );
    assert!(
        guard
            .try_enter_raw_handshake(mapped_proxy, &[v4_proxy])
            .expect("mapped trusted proxy exempted")
            .is_none()
    );
}

#[tokio::test]
async fn prefixed_stream_releases_prefix_buffer_after_draining() {
    let (mut client, server) = tokio::io::duplex(64);
    tokio::io::AsyncWriteExt::write_all(&mut client, b"tail")
        .await
        .expect("write");
    drop(client);

    let mut prefixed = PrefixedStream::new(b"head-".to_vec(), server);
    let mut head = [0u8; 5];
    prefixed.read_exact(&mut head).await.expect("read prefix");
    assert_eq!(&head, b"head-");
    assert_eq!(prefixed.prefix.capacity(), 0, "读完预读前缀后应释放堆缓冲");

    let mut rest = Vec::new();
    prefixed.read_to_end(&mut rest).await.expect("read tail");
    assert_eq!(&rest, b"tail");
}

#[test]
fn forwarded_headers_parse_ports_bracketed_ipv6_and_skip_empty_second_header() {
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let proxy: IpAddr = "10.0.0.2".parse().expect("proxy");
    let v4_client: IpAddr = "203.0.113.9".parse().expect("v4");
    let v6_client: IpAddr = "2001:db8::42".parse().expect("v6");

    let xff_v4_port = build_request(&[
        ("x-forwarded-for", b"203.0.113.9:54321, [::ffff:10.0.0.2]"),
        ("x-forwarded-for", b"   "),
    ]);
    assert_eq!(
        resolve_client_ip(
            loopback,
            &xff_v4_port,
            &[proxy],
            ClientIpHeader::XForwardedFor
        ),
        v4_client
    );
    let xff_v4_port2 = build_request(&[
        ("x-forwarded-for", b"203.0.113.9:54321"),
        ("x-forwarded-for", b"   "),
    ]);
    assert_eq!(
        resolve_client_ip(
            loopback,
            &xff_v4_port2,
            &[proxy],
            ClientIpHeader::XForwardedFor
        ),
        v4_client
    );

    let xff_v6_bracket =
        build_request(&[("x-forwarded-for", b"[2001:db8::42]:443, 10.0.0.2:8080")]);
    assert_eq!(
        resolve_client_ip(
            loopback,
            &xff_v6_bracket,
            &[proxy],
            ClientIpHeader::XForwardedFor
        ),
        v6_client
    );

    let xff_v6_bare_bracket = build_request(&[("x-forwarded-for", b"[2001:db8::42]")]);
    assert_eq!(
        resolve_client_ip(
            loopback,
            &xff_v6_bare_bracket,
            &[proxy],
            ClientIpHeader::XForwardedFor
        ),
        v6_client
    );

    let real_v6_port = build_request(&[("x-real-ip", b"[2001:db8::42]:9000"), ("x-real-ip", b"")]);
    assert_eq!(
        resolve_client_ip(loopback, &real_v6_port, &[proxy], ClientIpHeader::XRealIp),
        v6_client
    );

    let real_v4_port = build_request(&[("x-real-ip", b"203.0.113.9:12345")]);
    assert_eq!(
        resolve_client_ip(loopback, &real_v4_port, &[proxy], ClientIpHeader::XRealIp),
        v4_client
    );
}

#[test]
fn unauth_link_cap_allows_eight_way_reconnect_storm() {
    let guard = Arc::new(IpGuard::default());
    let ip: IpAddr = "198.51.100.7".parse().expect("ip");
    let mut permits = Vec::new();
    for _ in 0..8 {
        permits.push(guard.try_enter_link(ip).expect("8 路重连风暴不应触发 429"));
    }
    while permits.len() < MAX_UNAUTH_LINKS_PER_IP {
        permits.push(guard.try_enter_link(ip).expect("上限内应允许"));
    }
    assert!(guard.try_enter_link(ip).is_err(), "超出上限仍须返回拒绝");
}

#[test]
fn xff_trailing_nbsp_header_or_suffix_falls_back_to_peer_ip() {
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let proxy: IpAddr = "10.0.0.2".parse().expect("proxy");

    // 尾随仅含 NBSP（\xc2\xa0）的 XFF 头不得被 Unicode trim 跳过而继续信任前一行伪造头。
    let nbsp_hdr = build_request(&[
        ("x-forwarded-for", b"198.51.100.42"),
        ("x-forwarded-for", b"\xc2\xa0"),
    ]);
    assert_eq!(
        resolve_client_ip(loopback, &nbsp_hdr, &[proxy], ClientIpHeader::XForwardedFor),
        loopback
    );

    // 单项末尾携带 NBSP（如 "198.51.100.42\xc2\xa0"）同样必须回退 peer_ip。
    let nbsp_suffix = build_request(&[("x-forwarded-for", b"198.51.100.42\xc2\xa0")]);
    assert_eq!(
        resolve_client_ip(
            loopback,
            &nbsp_suffix,
            &[proxy],
            ClientIpHeader::XForwardedFor
        ),
        loopback
    );
}

#[test]
fn parse_raw_auth_headers_rejects_bare_crlf_and_duplicate_authorization() {
    let valid = b"GET /hub?node_id=n1 HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer s3cr3t\r\n\r\n";
    let parsed = parse_raw_auth_headers(valid).expect("合法头应通过");
    assert_eq!(parsed.bearer, Some("s3cr3t"));
    assert!(!parsed.has_origin);

    for bad in [
        &b"GET /hub HTTP/1.1\nHost: x\r\n\r\n"[..],
        &b"GET /hub HTTP/1.1\r\nHost: x\nAuthorization: Bearer s3cr3t\r\n\r\n"[..],
        &b"GET /hub HTTP/1.1\r\nHost: x\rAuthorization: Bearer s3cr3t\r\n\r\n"[..],
        &b"GET /hub HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer a\r\nAuthorization: Bearer b\r\n\r\n"[..],
        &b"GET /hub HTTP/1.1\r\nHost: x\r\nAuthorization: Basic abc\r\nAuthorization: Bearer s3cr3t\r\n\r\n"[..],
        &b"GET /hub HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer s3cr3t\r\n"[..],
    ] {
        assert!(
            parse_raw_auth_headers(bad).is_err(),
            "必须拒绝非法请求头: {:?}",
            String::from_utf8_lossy(bad)
        );
    }

    let dup_req = build_request(&[
        ("authorization", b"Bearer first"),
        ("authorization", b"Bearer second"),
    ]);
    assert!(
        bearer_token(&dup_req).is_none(),
        "重复 Authorization 必须拒绝"
    );
}

#[test]
fn cap_buckets_prunes_expired_entries_before_evicting_banned_ip() {
    let guard = Arc::new(IpGuard::default());
    let now = Instant::now();
    let expired_ts = now
        .checked_sub(RATE_WINDOW + Duration::from_secs(1))
        .expect("past");
    let banned_ip: IpAddr = "203.0.113.250".parse().expect("banned");
    {
        let mut state = guard.inner.lock().expect("lock");
        // 阻止 maybe_prune 自动触发，验证 cap_buckets 自身必须先清理过期桶。
        state.last_prune = Some(now);
        for i in 0..(MAX_TRACKED_IPS - 1) {
            let ip = IpAddr::V4(Ipv4Addr::new(192, 0, (i / 256) as u8, (i % 256) as u8));
            state.auth_fails.insert(ip, VecDeque::from([expired_ts]));
        }
        let banned_q: VecDeque<Instant> = (0..MAX_AUTH_FAILS_PER_IP).map(|_| now).collect();
        state.auth_fails.insert(banned_ip, banned_q);
        assert_eq!(state.auth_fails.len(), MAX_TRACKED_IPS);
    }
    guard.record_auth_fail("198.51.100.99".parse().expect("new ip"));
    assert!(
        guard.is_auth_blocked(banned_ip),
        "过期桶应优先被清理，已封禁 IP 不得被挤出"
    );
    let len = guard.inner.lock().expect("lock").auth_fails.len();
    assert_eq!(len, 2, "过期桶清理后仅应保留已封禁 IP 与新 IP");
}

#[test]
fn ct_eq_matches_equal_and_handles_length_differences() {
    assert!(ct_eq("super-secret-token", "super-secret-token"));
    assert!(!ct_eq("super-secret-token", "super-secret-tokeN"));
    assert!(!ct_eq("short", "much-longer-secret-token"));
    assert!(!ct_eq("", "non-empty"));
    assert!(ct_eq("", ""));
}

#[tokio::test]
async fn incremental_http_readers_handle_crlf_boundary_splits_across_reads() {
    use tokio::io::AsyncWriteExt;

    // 1. read_request_line：`\r` 与 `\n` 被拆到两次独立读取边界。
    let (mut tx, mut rx) = tokio::io::duplex(64);
    let writer = tokio::spawn(async move {
        tx.write_all(b"GET /hub?node_id=n1 HTTP/1.1\r")
            .await
            .expect("part 1");
        tokio::task::yield_now().await;
        tx.write_all(b"\nHost: relay\r\n\r\n")
            .await
            .expect("part 2");
    });
    let (raw, line) = read_request_line(&mut rx, Duration::from_secs(1))
        .await
        .expect("read_request_line split");
    writer.await.expect("join");
    assert_eq!(line, "GET /hub?node_id=n1 HTTP/1.1");
    assert!(raw.starts_with(b"GET /hub?node_id=n1 HTTP/1.1\r\n"));

    // 2. read_http_headers：覆盖 `\r|\n\r\n`、`\r\n|\r\n`、`\r\n\r|\n` 与逐字节拆包边界。
    let full = b"GET /hub HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer tok\r\n\r\ntrailing";
    let expected_end = full.len() - b"trailing".len();
    for split_at in [expected_end - 3, expected_end - 2, expected_end - 1] {
        let (mut tx, mut rx) = tokio::io::duplex(256);
        let mut prefix = full[..split_at].to_vec();
        let rest = full[split_at..].to_vec();
        let w = tokio::spawn(async move {
            tx.write_all(&rest).await.expect("write rest");
        });
        let end = read_http_headers(
            &mut rx,
            &mut prefix,
            tokio::time::Instant::now() + Duration::from_secs(1),
        )
        .await
        .expect("read_http_headers split");
        w.await.expect("join");
        assert_eq!(end, expected_end, "split_at={split_at}");
        assert_eq!(&prefix[..end], &full[..expected_end]);
    }

    // 3. 逐字节写入，确保增量扫描在多次迭代中始终精准命中 `\r\n\r\n`。
    let (mut tx, mut rx) = tokio::io::duplex(256);
    let w = tokio::spawn(async move {
        for &b in full {
            tx.write_all(&[b]).await.expect("byte");
            tokio::task::yield_now().await;
        }
    });
    let mut prefix = Vec::new();
    let end = read_http_headers(
        &mut rx,
        &mut prefix,
        tokio::time::Instant::now() + Duration::from_secs(1),
    )
    .await
    .expect("byte-by-byte headers");
    w.await.expect("join");
    assert_eq!(end, expected_end);
}
