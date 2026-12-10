//! 远程 WSS 盲转中继传输实现（显式 `rustls` TLS + Noise XX 端到端加密）。

mod listener;

use std::sync::Arc;

use async_trait::async_trait;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderValue};

use crate::crypto::{NoiseKeypair, handshake_pinned_initiator, require_pinned_pub_key};
use crate::traits::{Channel, Endpoint, Listener, Transport, TransportError};
use crate::ws::{
    PRE_AUTH_READ_LIMIT, WsChannel, build_tls_client_config, connect_client_ws, ws_config,
};

use listener::WssListener;

/// WSS 中继传输实现。
#[derive(Debug, Default, Clone)]
pub struct WssTransport {
    hub_identity: Option<(String, Arc<NoiseKeypair>)>,
    client_keypair: Option<Arc<NoiseKeypair>>,
    extra_tls_roots: Vec<Vec<u8>>,
}

impl WssTransport {
    /// 客户端模式：用于 Link 通过中继拨号连接 Hub。
    pub fn client(keypair: Option<NoiseKeypair>) -> Self {
        Self {
            hub_identity: None,
            client_keypair: keypair.map(Arc::new),
            extra_tls_roots: Vec::new(),
        }
    }

    /// 服务端模式：用于 Hub 注册到 WSS 中继并接收远端 Link 接入。
    pub fn for_hub(node_id: String, keypair: NoiseKeypair) -> Self {
        Self {
            hub_identity: Some((node_id, Arc::new(keypair))),
            client_keypair: None,
            extra_tls_roots: Vec::new(),
        }
    }

    /// 附加受信任的 DER 根证书（用于本地自签 TLS 中继端到端测试，绝不跳过证书链校验）。
    #[doc(hidden)]
    pub fn with_extra_tls_root_der(mut self, cert_der: Vec<u8>) -> Self {
        self.extra_tls_roots.push(cert_der);
        self
    }

    fn tls_config(&self) -> Result<Option<Arc<rustls::ClientConfig>>, TransportError> {
        if self.extra_tls_roots.is_empty() {
            Ok(None)
        } else {
            Ok(Some(build_tls_client_config(&self.extra_tls_roots)?))
        }
    }
}

#[async_trait]
impl Transport for WssTransport {
    fn name(&self) -> &'static str {
        "wss"
    }

    async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
        match endpoint {
            Endpoint::WssRelay {
                relay_url,
                node_id,
                expected_pub_key,
            } => {
                let pinned = require_pinned_pub_key(expected_pub_key.as_deref())?;
                let ws_url = build_relay_ws_url(relay_url, "link", "node_id", node_id, false)?;
                let display = sanitize_relay_url_for_pairing(relay_url);
                let tls_cfg = self.tls_config()?;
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
                let ch =
                    handshake_pinned_initiator(raw, self.client_keypair.as_deref(), pinned).await?;
                ch.unlock_large_frames();
                Ok(ch)
            }
            Endpoint::LanWs { .. } => Err(TransportError::Connect(
                "WssTransport 不处理局域网端点".into(),
            )),
        }
    }

    async fn listen(&self, bind_addr: &str) -> Result<Box<dyn Listener>, TransportError> {
        let Some((node_id, keypair)) = &self.hub_identity else {
            return Err(TransportError::Bind(
                "WSS 监听需要通过 WssTransport::for_hub 指定节点身份与密钥对".into(),
            ));
        };
        let tls_cfg = self.tls_config()?;
        Ok(Box::new(WssListener::connect(
            bind_addr,
            node_id.clone(),
            Arc::clone(keypair),
            tls_cfg,
        )?))
    }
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
    let query = normalized
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(""));
    let base = sanitize_relay_url_for_pairing(&normalized);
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
            let decoded_key = percent_decode_param(raw_key);
            // 解码后再比对，防止 %74oken 或 %6eode_id 绕过剥离与防覆盖过滤。
            if decoded_key == "token" || decoded_key == param_key {
                continue;
            }
            out.push('&');
            out.push_str(pair);
        }
    }
    Ok(out)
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
    let ws_url = build_relay_ws_url(&normalized, route, param_key, param_val, true)?;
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
            && percent_decode_param(k) == "token"
            && !v.is_empty()
        {
            return Some(percent_decode_param(v));
        }
    }
    None
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn percent_decode_param(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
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
        use futures_util::{SinkExt, StreamExt};
        use rustls::pki_types::PrivateKeyDer;
        use tokio::net::TcpListener;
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
            let (mut l_tx, mut l_rx) = link_opt.expect("link").split();
            let (mut b_tx, mut b_rx) = bridge_opt.expect("bridge").split();
            async fn send_frag<S, E>(sink: &mut S, msg: Message) -> Result<(), ()>
            where
                S: SinkExt<Message, Error = E> + Unpin,
            {
                use tokio_tungstenite::tungstenite::protocol::frame::Frame;
                use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
                match msg {
                    Message::Binary(bytes) if bytes.len() > crate::ws::MAX_WS_FRAME_BYTES => {
                        let mut off = 0;
                        while off < bytes.len() {
                            let end = (off + crate::ws::MAX_WS_FRAME_BYTES).min(bytes.len());
                            let op = if off == 0 {
                                OpCode::Data(Data::Binary)
                            } else {
                                OpCode::Data(Data::Continue)
                            };
                            let f = Frame::message(bytes.slice(off..end), op, end == bytes.len());
                            sink.feed(Message::Frame(f)).await.map_err(|_| ())?;
                            off = end;
                        }
                        sink.flush().await.map_err(|_| ())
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
        let hub_kp = NoiseKeypair::generate().expect("hub kp");
        let hub_pub = hub_kp.public_base64();
        let hub_wss = WssTransport::for_hub("node-tls-1".into(), hub_kp)
            .with_extra_tls_root_der(cert_der.clone());
        let hub_listener = hub_wss
            .listen(&format!("wss://localhost:{port}?token=tls-secret"))
            .await
            .expect("hub listen");

        tokio::time::timeout(std::time::Duration::from_secs(5), hub_ready.notified())
            .await
            .expect("等待 Hub 完成真 TLS /hub 注册超时");

        let client_wss = WssTransport::client(None).with_extra_tls_root_der(cert_der);
        let endpoint = Endpoint::WssRelay {
            relay_url: format!("wss://localhost:{port}"),
            node_id: "node-tls-1".into(),
            expected_pub_key: Some(hub_pub),
        };

        let (client_ch, server_ch) =
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(client_wss.connect(&endpoint), hub_listener.accept())
            })
            .await
            .expect("wss tls 建连超时");
        let client_ch = client_ch.expect("client connect");
        let server_ch = server_ch.expect("server accept");
        server_ch.unlock_large_frames();

        let payload = vec![0x5Au8; 96 * 1024];
        client_ch
            .send(payload.clone())
            .await
            .expect("send over wss");
        let got = server_ch.recv().await.expect("recv").expect("some");
        assert_eq!(got, payload);

        relay_task.abort();
    }
}
