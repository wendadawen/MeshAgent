//! 远程 WSS 盲转中继传输实现（显式 `rustls` TLS + Noise XX 端到端加密）。

mod listener;

use std::sync::Arc;

use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderValue};

use crate::crypto::{handshake_pinned_initiator, require_pinned_pub_key};
use crate::shared::{percent_decode, ws_config};
use crate::traits::{Channel, TransportError};
use crate::ws::{PRE_AUTH_READ_LIMIT, WsChannel, connect_client_ws};

pub use listener::WssListener;

/// 客户端经由远程 WSS 中继建立端到端 Noise XX 加密通道（强制公钥钉扎）。
pub(crate) async fn connect_wss(
    relay_url: &str,
    node_id: &str,
    expected_pub_key: Option<&str>,
    tls_cfg: Option<Arc<rustls::ClientConfig>>,
) -> Result<Box<dyn Channel>, TransportError> {
    let pinned = require_pinned_pub_key(expected_pub_key)?;
    let ws_url = build_relay_ws_url(relay_url, "link", "node_id", node_id, false)?;
    let display = sanitize_relay_url_for_pairing(relay_url);
    let (socket, budget) = connect_client_ws(
        ws_url.as_str(),
        ws_config(),
        tls_cfg,
        PRE_AUTH_READ_LIMIT,
        true,
        &display,
    )
    .await?;
    let raw: Box<dyn Channel> = Box::new(WsChannel::from_client(
        socket,
        format!("relay:{node_id}"),
        budget,
    ));
    let ch = handshake_pinned_initiator(raw, pinned).await?;
    ch.unlock_large_frames().await?;
    Ok(ch)
}

/// 校验并规范化中继地址：用标准 `http::Uri` 解析，非本机地址强制要求 `wss://` 且禁止嵌入 `user:pass@`。
pub fn validate_relay_url(raw: &str) -> Result<String, TransportError> {
    let trimmed = raw.trim();
    if trimmed.contains('#') {
        return Err(TransportError::Connect("中继地址不允许包含 # 片段".into()));
    }
    let uri: Uri = trimmed
        .parse()
        .map_err(|err| TransportError::Connect(format!("中继地址格式非法: {err}")))?;
    let scheme = uri.scheme_str().unwrap_or("");
    let is_plain_ws = match scheme {
        "wss" => false,
        "ws" => true,
        _ => {
            return Err(TransportError::Connect(
                "中继地址必须以 wss:// 或 ws:// 开头".into(),
            ));
        }
    };
    let authority = uri
        .authority()
        .ok_or_else(|| TransportError::Connect("中继地址缺少有效主机名".into()))?;
    if authority.as_str().contains('@') {
        return Err(TransportError::Connect(
            "中继地址不允许包含 user:pass@ 凭据，请使用 ?token= 参数".into(),
        ));
    }
    let raw_auth = authority.as_str();
    let raw_host = authority.host();
    let after_host = raw_auth.strip_prefix(raw_host).unwrap_or("");
    let port_valid = after_host.is_empty()
        || after_host.strip_prefix(':').is_some_and(|p| {
            !p.is_empty()
                && p.bytes().all(|b| b.is_ascii_digit())
                && p.parse::<u16>().is_ok_and(|port| port > 0)
        });
    if !port_valid {
        return Err(TransportError::Connect("中继地址主机或端口格式非法".into()));
    }
    let host = if let Some(inner) = raw_host.strip_prefix('[') {
        let Some(v6) = inner.strip_suffix(']') else {
            return Err(TransportError::Connect("IPv6 中继地址缺少右括号".into()));
        };
        if v6.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(TransportError::Connect("IPv6 中继地址非法".into()));
        }
        v6
    } else {
        raw_host
    };
    if host.is_empty() {
        return Err(TransportError::Connect("中继地址缺少有效主机名".into()));
    }
    if is_plain_ws && !is_loopback_host(host) {
        return Err(TransportError::Connect(
            "非本机中继地址必须使用 wss:// 加密传输".into(),
        ));
    }
    if let Some(secret) = extract_relay_token(trimmed) {
        HeaderValue::from_str(&format!("Bearer {secret}"))
            .map_err(|err| TransportError::Connect(format!("中继口令包含非法请求头字符: {err}")))?;
    }
    Ok(trimmed.to_string())
}

/// 剥离中继地址上的查询参数、片段与用户信息（如 `?token=...`、`user:pass@`），避免泄露到配对码、存储或日志。
pub fn sanitize_relay_url_for_pairing(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = trimmed.split(['?', '#']).next().unwrap_or("");
    let Some(scheme_end) = base.find("://") else {
        return base.trim_end_matches('/').to_string();
    };
    let rest = &base[scheme_end + 3..];
    let auth_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let clean_auth = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    format!(
        "{}{}{}",
        &base[..scheme_end + 3],
        clean_auth,
        &rest[auth_end..]
    )
    .trim_end_matches('/')
    .to_string()
}

pub(super) fn build_relay_ws_url(
    relay_url: &str,
    route: &str,
    param_key: &str,
    param_val: &str,
    include_query: bool,
) -> Result<String, TransportError> {
    let normalized = validate_relay_url(relay_url)?;
    Ok(build_relay_ws_url_normalized(
        &normalized,
        route,
        param_key,
        param_val,
        include_query,
    ))
}

fn build_relay_ws_url_normalized(
    normalized: &str,
    route: &str,
    param_key: &str,
    param_val: &str,
    include_query: bool,
) -> String {
    let query = normalized
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(""));
    let base = sanitize_relay_url_for_pairing(normalized);
    let encoded_val = percent_encode_param(param_val);
    let mut out = format!("{base}/{route}?{param_key}={encoded_val}");
    if include_query
        && let Some(q) = query
        && !q.is_empty()
    {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let raw_key = pair.split_once('=').map_or(pair, |(k, _)| k);
            let decoded_key = percent_decode(raw_key);
            // 解码后再比对，防止 %74oken 或 %6eode_id 绕过剥离与防覆盖过滤。
            if decoded_key == "token" || decoded_key == param_key {
                continue;
            }
            out.push('&');
            out.push_str(pair);
        }
    }
    out
}

/// 构造 Hub 侧连接中继的 HTTP 升级请求：将 `token` 从 URL 迁入 `Authorization: Bearer` 头，避免进入代理/反代访问日志。
pub(super) fn build_relay_request(
    relay_url: &str,
    route: &str,
    param_key: &str,
    param_val: &str,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, TransportError> {
    let normalized = validate_relay_url(relay_url)?;
    let token = extract_relay_token(&normalized);
    let ws_url = build_relay_ws_url_normalized(&normalized, route, param_key, param_val, true);
    let mut req = ws_url
        .into_client_request()
        .map_err(|err| TransportError::Connect(format!("构造中继请求失败: {err}")))?;
    if let Some(secret) = token {
        let val = HeaderValue::from_str(&format!("Bearer {secret}"))
            .map_err(|err| TransportError::Connect(format!("中继口令包含非法请求头字符: {err}")))?;
        req.headers_mut().insert(AUTHORIZATION, val);
    }
    Ok(req)
}

fn extract_relay_token(raw: &str) -> Option<String> {
    let query = raw.split_once('?')?.1.split('#').next().unwrap_or("");
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && percent_decode(k) == "token"
            && !v.is_empty()
        {
            return Some(percent_decode(v));
        }
    }
    None
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn percent_encode_param(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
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
        // 合法地址
        assert!(validate_relay_url("wss://relay.example.com").is_ok());
        assert!(validate_relay_url("ws://127.0.0.1:39780/?token=secret").is_ok());
        assert!(validate_relay_url("ws://[::1]:39780").is_ok());
        assert!(validate_relay_url("ws://localhost:39780").is_ok());
    }

    #[tokio::test]
    async fn real_tls_wss_relay_handshake_and_noise_exchange() {
        exercise_tls_unlock(Some(true)).await;
    }

    #[tokio::test]
    async fn relay_disconnect_wakes_pending_unlock() {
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

        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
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
                let ws =
                    tokio_tungstenite::accept_hdr_async(tls, |req: &Request, resp: Response| {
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
        let (client_ch, server_ch) =
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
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
}
