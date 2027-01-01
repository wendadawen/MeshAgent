//! WSS 中继 URL 校验、脱敏与真实 TLS 端到端放行单元测试。

use super::*;

#[test]
fn relay_url_sanitizes_secret_token_and_prevents_param_pollution() {
    assert_eq!(
        sanitize_relay_url_for_pairing("wss://user:pass@relay.example.com/?token=secret#frag"),
        "wss://relay.example.com"
    );
    assert_eq!(
        build_relay_ws_url(
            "wss://relay.example.com/?token=secret&node_id=evil&region=sg",
            "hub",
            "node_id",
            "hub-1",
            true
        )
        .expect("hub url"),
        "wss://relay.example.com/hub?node_id=hub-1&region=sg"
    );
    let req = build_relay_request(
        "wss://relay.example.com/?token=secret",
        "hub",
        "node_id",
        "hub-1",
    )
    .expect("hub request");
    assert_eq!(
        req.headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
        Some("Bearer secret")
    );
    assert_eq!(
        build_relay_ws_url(
            "wss://relay.example.com/?token=secret",
            "link",
            "node_id",
            "hub-1",
            false
        )
        .expect("link url"),
        "wss://relay.example.com/link?node_id=hub-1"
    );
}

#[test]
fn reject_non_loopback_plain_ws_and_malformed_relay_urls() {
    assert!(validate_relay_url("https://example.com").is_err());
    assert!(validate_relay_url("wss://").is_err());
    // 非本机一律强制 wss://（无论是否携带口令）
    assert!(validate_relay_url("ws://relay.example.com").is_err());
    assert!(validate_relay_url("ws://relay.example.com/?token=secret").is_err());
    assert!(validate_relay_url("ws://[::1]evil.com").is_err());
    assert!(validate_relay_url("ws://localhost:evil").is_err());
    assert!(validate_relay_url("wss://user:pass@relay.example.com").is_err());
    assert!(validate_relay_url("wss://relay.example.com#frag").is_err());
    // 合法地址（含大写 scheme 与各类合法回环表示）
    assert!(validate_relay_url("wss://relay.example.com").is_ok());
    assert_eq!(
        validate_relay_url("Wss://relay.example.com").expect("Wss"),
        "wss://relay.example.com"
    );
    assert_eq!(
        validate_relay_url("WS://127.0.0.2:39780").expect("WS 127.0.0.2"),
        "ws://127.0.0.2:39780"
    );
    assert!(validate_relay_url("ws://127.0.0.1:39780/?token=secret").is_ok());
    assert!(validate_relay_url("ws://[::1]:39780").is_ok());
    assert!(validate_relay_url("ws://[0:0:0:0:0:0:0:1]:39780").is_ok());
    assert!(validate_relay_url("ws://[::ffff:127.0.0.1]:39780").is_ok());
    assert!(validate_relay_url("ws://localhost:39780").is_ok());
}

#[test]
fn sanitize_and_redact_block_all_userinfo_bypass_vectors() {
    let cases = [
        ("user:pass@relay.example.com/ws", "relay.example.com/ws"),
        ("//user:pass@relay.example.com/ws", "//relay.example.com/ws"),
        (
            "wss://relay.example.com/proxy/http://user:pass@inner/p",
            "wss://relay.example.com/proxy/http://inner/p",
        ),
        (
            "wss://user:pa/ss@relay.example.com/ws",
            "wss://relay.example.com/ws",
        ),
        (
            "wss:///user:pass@relay.example.com/ws",
            "wss:///relay.example.com/ws",
        ),
        (
            "wss://user:p://ass@relay.example.com/ws",
            "wss://relay.example.com/ws",
        ),
        (
            "wss://user:pass@relay.example.com/ws/@alice?token=s#f",
            "wss://relay.example.com/ws/@alice",
        ),
    ];
    for (input, expected) in cases {
        let sanitized = sanitize_relay_url_for_pairing(input);
        assert_eq!(sanitized, expected, "pairing sanitize failed for {input}");
        assert!(!sanitized.contains("pass"), "leaked pass in {sanitized}");
        assert!(!sanitized.contains("ass@"), "leaked ass@ in {sanitized}");

        let debug = redact_relay_url_for_debug(input);
        assert!(!debug.contains("user:"), "leaked user in {debug}");
        assert!(!debug.contains("pass"), "leaked pass in {debug}");
        assert!(!debug.contains("pa/ss"), "leaked pa/ss in {debug}");
        assert!(!debug.contains("p://ass"), "leaked p://ass in {debug}");
    }
    let dbg_q = redact_relay_url_for_debug("wss://u:p@relay.example.com/?token=secret#frag");
    assert_eq!(
        dbg_q,
        "wss://[REDACTED]@relay.example.com/?[REDACTED]#[REDACTED]"
    );
}

#[test]
fn sanitize_redact_and_query_filter_cover_nested_at_secret_numeric_pass_and_double_encoding() {
    let leak_cases = [
        (
            "wss://relay.example.com/proxy/user:pass@host/http://a:b@inner/p",
            "wss://relay.example.com/proxy/host/http://inner/p",
            &["user:", "pass", "a:b"][..],
        ),
        (
            "wss://relay.example.com/@secret@host/ws",
            "wss://relay.example.com/host/ws",
            &["@secret", "secret@"][..],
        ),
    ];
    for (input, expected, forbidden) in leak_cases {
        let sanitized = sanitize_relay_url_for_pairing(input);
        assert_eq!(sanitized, expected, "sanitize failed for {input}");
        let redacted = redact_relay_url_for_debug(input);
        for word in forbidden {
            assert!(
                !sanitized.contains(word),
                "sanitize leaked {word} in {sanitized} (from {input})"
            );
            assert!(
                !redacted.contains(word),
                "redact leaked {word} in {redacted} (from {input})"
            );
        }
    }

    // 仅日志脱敏路径继续隐藏疑似数字密码的 userinfo；配对/建连路径不得把合法 host:port 改写为路径里的域名。
    for (raw, forbidden) in [
        (
            "wss://alice.smith:1234/ws@relay.example.com/ws",
            &["alice.smith", "1234", "ws@"][..],
        ),
        (
            "wss://user:123/456@relay.example.com/ws",
            &["user:123", "456@"][..],
        ),
    ] {
        let debug_numeric = redact_relay_url_for_debug(raw);
        assert_eq!(debug_numeric, "wss://[REDACTED]@relay.example.com/ws");
        for word in forbidden {
            assert!(!debug_numeric.contains(word));
        }
    }

    // P0 回归：显式端口 + 路径含 `x@evil.com` 绝不得被启发式改写为 evil.com 或外泄 Bearer 口令。
    for (raw, expected_scheme, expected_auth, expected_sanitized) in [
        (
            "wss://relay.example.com:443/a/x@evil.com?token=SECRET",
            "wss",
            "relay.example.com:443",
            "wss://relay.example.com:443/a/evil.com",
        ),
        (
            "ws://127.0.0.1:8080/a/x@evil.com?token=SECRET",
            "ws",
            "127.0.0.1:8080",
            "ws://127.0.0.1:8080/a/evil.com",
        ),
        (
            "wss://[::1]:8443/a/x@evil.com?token=SECRET",
            "wss",
            "[::1]:8443",
            "wss://[::1]:8443/a/evil.com",
        ),
    ] {
        assert_eq!(sanitize_relay_url_for_pairing(raw), expected_sanitized);
        let req = build_relay_request(raw, "hub", "node_id", "hub-1").expect("build req");
        assert_eq!(req.uri().scheme_str(), Some(expected_scheme));
        assert_eq!(
            req.uri().authority().map(|a| a.as_str()),
            Some(expected_auth),
            "中继请求主机不得被路径里的 @ 劫持: {raw}"
        );
        assert_eq!(
            req.headers()
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer SECRET")
        );
        let link_url = build_relay_ws_url(raw, "link", "node_id", "hub-1", false).expect("link");
        let parsed: Uri = link_url.parse().expect("parse link");
        assert_eq!(parsed.scheme_str(), Some(expected_scheme));
        assert_eq!(parsed.authority().map(|a| a.as_str()), Some(expected_auth));
    }

    // 回退路径（非 ws/wss、含控制字符或嵌套 ://）下，合法 host:port（含 IPv6 [::1]:443）且不含 @ 时绝不误剥端口或劫持主机。
    for (raw, expected) in [
        (
            "https://[::1]:443/a/x@evil.com",
            "https://[::1]:443/a/evil.com",
        ),
        (
            "http://relay.example.com:8080/a/x@evil.com",
            "http://relay.example.com:8080/a/evil.com",
        ),
        (
            "wss://relay.example.com:443/a/x@evil.com/b\x01",
            "wss://relay.example.com:443/a/evil.com/b\x01",
        ),
        (
            "https://relay.example.com:443/wrap/https://127.0.0.1:8443/a/x@evil.com",
            "https://relay.example.com:443/wrap/https://127.0.0.1:8443/a/evil.com",
        ),
        ("https://alice:s3cr3t/path@evil.com", "https://evil.com"),
        ("https://alice:99999/path@evil.com", "https://evil.com"),
        ("wss://[::1]:99999/path@evil.com", "wss://evil.com"),
    ] {
        assert_eq!(
            sanitize_relay_url_for_pairing(raw),
            expected,
            "回退净化结果不符合预期: {raw}"
        );
    }
    assert_eq!(
        redact_relay_url_for_debug("wss://[::1]:443/a/x@evil.com"),
        "wss://[::1]:443/a/[REDACTED]@evil.com"
    );
    // 日志脱敏在 `user:纯数字密码/前缀://secret@host` 与嵌套路径下必须整段遮罩，不漏出 `alice:1234`。
    for (raw, expected, forbidden) in [
        (
            "wss://alice:1234/p://s3cr3t@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["alice", "1234", "s3cr3t"][..],
        ),
        (
            "wss://relay.example.com/proxy/http://alice:1234/p://s3cr3t@inner",
            "wss://relay.example.com/proxy/http://[REDACTED]@inner",
            &["alice", "1234", "s3cr3t"][..],
        ),
    ] {
        let redacted = redact_relay_url_for_debug(raw);
        assert_eq!(redacted, expected, "raw: {raw}");
        for word in forbidden {
            assert!(
                !redacted.contains(word),
                "日志脱敏残留 {word:?}: raw={raw}, redacted={redacted}"
            );
        }
    }

    // 多轮编码与大小写混淆的 token / node_id 参数必须全部剥离。
    let normalized = build_relay_ws_url_normalized(
        "wss://relay.example.com/?TOKEN=a&%2574oken=b&%74oken=c&NODE_ID=evil&%256eode_id=bad&ok=1",
        "hub",
        "node_id",
        "real-hub",
        true,
    )
    .expect("normalized");
    assert_eq!(
        normalized,
        "wss://relay.example.com/hub?node_id=real-hub&ok=1"
    );
}

#[test]
fn validate_relay_url_rejects_trim_crlf_duplicate_token_and_invalid_utf8() {
    let bad_urls = [
        "\r\nwss://relay.example.com",
        "wss://relay.example.com\r\n",
        " wss://relay.example.com",
        "wss://relay.example.com/?token=good&token=bad%0d%0aX-Inject:1",
        "wss://relay.example.com/?token=good&%74oken=bad%0d%0aX-Inject:1",
        "wss://relay.example.com/?%74oken=bad%0d%0aX-Inject:1",
        "wss://relay.example.com/?token=good&TOKEN=dup",
        "wss://relay.example.com/?token=%FF%FE",
        "wss://relay.example.com/?extra=%FF%FE",
        "wss://relay.example.com/?extra=a%250d%250ab",
    ];
    for bad in bad_urls {
        assert!(
            validate_relay_url(bad).is_err(),
            "必须拒绝非法中继地址: {bad:?}"
        );
    }
    assert!(validate_relay_url("wss://relay.example.com/?token=abc%25def&region=sg").is_ok());
}

#[tokio::test]
async fn connect_and_listener_reject_invalid_node_id() {
    let kp = Arc::new(crate::crypto::NoiseKeypair::generate().expect("kp"));
    let pub_key = kp.public_base64();
    for bad in ["", "   ", "node with space", &"x".repeat(129)] {
        assert!(
            WssListener::connect("wss://relay.example.com", bad.into(), Arc::clone(&kp)).is_err(),
            "WssListener 必须拒绝非法 node_id: {bad:?}"
        );
        assert!(
            connect_wss("wss://relay.example.com", bad, Some(&pub_key), None)
                .await
                .is_err(),
            "connect_wss 必须拒绝非法 node_id: {bad:?}"
        );
    }
}

#[tokio::test]
async fn real_tls_wss_relay_handshake_and_noise_exchange() {
    exercise_tls_unlock(Some(true)).await;
}

#[tokio::test]
async fn relay_shutdown_wakes_pending_unlock() {
    exercise_tls_unlock(None).await;
}

#[tokio::test]
async fn relay_refusal_fails_unlock() {
    exercise_tls_unlock(Some(false)).await;
}

async fn exercise_tls_unlock(ack: Option<bool>) {
    use futures_util::{SinkExt, StreamExt};
    use rustls::pki_types::PrivateKeyDer;
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::time::timeout;
    use tokio_rustls::TlsAcceptor;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    // 1. 用 rcgen 生成 localhost 自签证书并启动真实 TLS 服务端（模拟 Nginx/Caddy + wss-relay）
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("generate self-signed cert");
    let cert_der = certified.cert.der().to_vec();
    let key_der = PrivateKeyDer::Pkcs8(certified.key_pair.serialize_der().into());

    let server_cfg = rustls::ServerConfig::builder_with_provider(crate::ws::tls_provider())
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key_der)
        .expect("tls server cfg");
    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();

    let hub_ready = Arc::new(tokio::sync::Notify::new());
    let hub_ready_tx = Arc::clone(&hub_ready);
    let (control_tx, control_rx) = tokio::sync::oneshot::channel();

    // 迷你真 TLS 中继桩：验证 Hub Bearer 头、通知 /hub、桥接 /link <-> /bridge
    let relay_task = tokio::spawn(async move {
        let mut hub_ctrl_opt = None;
        let mut link_opt = None;
        let mut bridge_opt = None;
        for _ in 0..3 {
            let (tcp, _) = listener.accept().await.expect("accept");
            let tls = acceptor.accept(tcp).await.expect("tls accept");
            let mut path = String::new();
            let mut auth_ok = false;
            let ws = tokio_tungstenite::accept_hdr_async(tls, |req: &Request, resp: Response| {
                path = req.uri().path().to_string();
                auth_ok = req
                    .headers()
                    .get(AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    == Some("Bearer tls-secret");
                Ok(resp)
            })
            .await
            .expect("ws accept");
            match path.as_str() {
                "/hub" => {
                    assert!(auth_ok, "Hub 必须经 Authorization: Bearer 鉴权");
                    hub_ctrl_opt = Some(ws);
                    hub_ready_tx.notify_one();
                }
                "/link" => {
                    link_opt = Some(ws);
                    if let Some(hub_ctrl) = hub_ctrl_opt.as_mut() {
                        hub_ctrl
                            .send(Message::Text(
                                r#"{"type":"accept","conn_id":"cid-tls-1"}"#.into(),
                            ))
                            .await
                            .expect("send notice");
                    }
                }
                "/bridge" => {
                    assert!(auth_ok, "Bridge 必须经 Authorization: Bearer 鉴权");
                    bridge_opt = Some(ws);
                }
                other => panic!("意外路径: {other}"),
            }
        }
        assert!(control_tx.send(hub_ctrl_opt.expect("控制通道")).is_ok());
        let (mut l_tx, mut l_rx) = link_opt.expect("link").split();
        let (mut b_tx, mut b_rx) = bridge_opt.expect("bridge").split();
        async fn send_frag<S, E>(sink: &mut S, msg: Message) -> Result<(), ()>
        where
            S: SinkExt<Message, Error = E> + Unpin,
            E: From<std::io::Error>,
        {
            use tokio_tungstenite::tungstenite::protocol::frame::coding::Data;
            match msg {
                Message::Binary(bytes) if bytes.len() > crate::shared::MAX_WS_FRAME_BYTES => {
                    crate::shared::send_fragmented(sink, bytes, Data::Binary)
                        .await
                        .map_err(|_| ())
                }
                other => sink.send(other).await.map_err(|_| ()),
            }
        }
        loop {
            tokio::select! {
                m = l_rx.next() => match m {
                    Some(Ok(msg)) if !matches!(msg, Message::Close(_)) => {
                        if send_frag(&mut b_tx, msg).await.is_err() { break; }
                    }
                    _ => break,
                },
                m = b_rx.next() => match m {
                    Some(Ok(msg)) if !matches!(msg, Message::Close(_)) => {
                        if send_frag(&mut l_tx, msg).await.is_err() { break; }
                    }
                    _ => break,
                },
            }
        }
    });

    // 2. 用真实 wss:// 地址连接（验证显式 rustls ring 配置 + Noise XX + 公钥钉扎 + 大帧）
    let hub_kp = Arc::new(crate::crypto::NoiseKeypair::generate().expect("hub kp"));
    let hub_pub = hub_kp.public_base64();
    let tls_cfg = crate::ws::build_tls_client_config(&[cert_der]).expect("tls cfg");
    let hub_listener = WssListener::connect_with_tls(
        &format!("wss://localhost:{port}?token=tls-secret"),
        "node-tls-1".into(),
        hub_kp,
        Arc::clone(&tls_cfg),
    )
    .expect("hub listen");

    tokio::time::timeout(std::time::Duration::from_secs(5), hub_ready.notified())
        .await
        .expect("等待 Hub 完成真 TLS /hub 注册超时");

    let relay_url = format!("wss://localhost:{port}");
    let (client_ch, server_ch) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        use crate::traits::Listener;
        tokio::join!(
            connect_wss(&relay_url, "node-tls-1", Some(&hub_pub), Some(tls_cfg)),
            hub_listener.accept()
        )
    })
    .await
    .expect("wss tls 建连超时");
    let client_ch = client_ch.expect("client connect");
    let server_ch = server_ch.expect("server accept");
    let mut control = timeout(Duration::from_secs(2), control_rx)
        .await
        .expect("等待控制通道超时")
        .expect("控制通道已关闭");
    let mut unlock = server_ch.unlock_large_frames();
    let request = tokio::select! {
        biased;
        result = &mut unlock => panic!("未收到回执就结束放行：{result:?}"),
        item = timeout(Duration::from_secs(2), control.next()) => {
            item.expect("未收到放行请求").expect("控制通道关闭").expect("读取放行请求")
        }
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(request.to_text().expect("文本请求"))
            .expect("放行指令"),
        serde_json::json!({"type": "unlock", "conn_id": "cid-tls-1"})
    );
    assert!(
        futures_util::poll!(&mut unlock).is_pending(),
        "发出请求后仍须等待回执"
    );
    if let Some(ok) = ack {
        let msg = serde_json::json!({"type":"unlock_ack", "conn_id":"cid-tls-1", "ok":ok});
        control
            .send(Message::Text(msg.to_string().into()))
            .await
            .expect("发送放行回执");
    } else {
        control.close(None).await.expect("关闭控制通道");
        // 控制通道闪断允许换代，监督器退出时必须立即唤醒等待者。
        drop(hub_listener);
    }
    let result = timeout(Duration::from_secs(2), unlock)
        .await
        .expect("放行等待者未及时唤醒");
    if ack != Some(true) {
        assert!(matches!(result, Err(TransportError::Io(_))));
        relay_task.abort();
        return;
    }
    result.expect("中继确认放行");

    let payload = vec![0x5Au8; 96 * 1024];
    client_ch
        .send(payload.clone())
        .await
        .expect("send over wss");
    let got = timeout(Duration::from_secs(2), server_ch.recv())
        .await
        .expect("放行后接收大帧超时")
        .expect("接收大帧")
        .expect("放行后通道意外关闭");
    assert_eq!(got, payload);

    relay_task.abort();
}
