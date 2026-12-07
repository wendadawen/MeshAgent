//! 远程 WSS 盲转中继传输实现（全程 Noise XX 端到端加密）。

mod listener;

use async_trait::async_trait;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderValue};

use crate::crypto::{NoiseKeypair, decode_public_key, handshake_initiator};
use crate::traits::{Channel, Endpoint, Listener, Transport, TransportError};
use crate::ws::{WsChannel, ws_config};

use listener::WssListener;

/// WSS 中继传输实现。
#[derive(Debug, Default, Clone)]
pub struct WssTransport {
    hub_identity: Option<(String, NoiseKeypair)>,
    client_keypair: Option<NoiseKeypair>,
}

impl WssTransport {
    /// 客户端模式：用于 Link 通过中继拨号连接 Hub。
    pub fn client(keypair: Option<NoiseKeypair>) -> Self {
        Self {
            hub_identity: None,
            client_keypair: keypair,
        }
    }

    /// 服务端模式：用于 Hub 注册到 WSS 中继并接收远端 Link 接入。
    pub fn for_hub(node_id: String, keypair: NoiseKeypair) -> Self {
        Self {
            hub_identity: Some((node_id, keypair)),
            client_keypair: None,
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
                let pinned = expected_pub_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|k| !k.is_empty())
                    .ok_or_else(|| {
                        TransportError::Codec("缺少 Hub 公钥指纹，拒绝经中继建立未钉扎连接".into())
                    })?;
                decode_public_key(pinned)?;
                let ws_url = build_relay_ws_url(relay_url, "link", "node_id", node_id, false)?;
                let (socket, _) =
                    tokio_tungstenite::connect_async_with_config(&ws_url, Some(ws_config()), false)
                        .await
                        .map_err(|err| TransportError::Connect(format!("{ws_url}: {err}")))?;
                let raw: Box<dyn Channel> =
                    Box::new(WsChannel::from_client(socket, format!("relay:{node_id}")));
                let kp = match &self.client_keypair {
                    Some(kp) => kp.clone(),
                    None => NoiseKeypair::generate()?,
                };
                let enc = handshake_initiator(raw, &kp, Some(pinned)).await?;
                Ok(Box::new(enc))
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
        Ok(Box::new(WssListener::connect(
            bind_addr,
            node_id.clone(),
            keypair.clone(),
        )?))
    }
}

/// 校验并规范化中继地址（必须为 `ws://` 或 `wss://`；非回环地址禁止通过明文 `ws://` 携带注册口令）。
pub fn validate_relay_url(raw: &str) -> Result<String, TransportError> {
    let trimmed = raw.trim();
    let is_plain_ws = if trimmed.starts_with("wss://") {
        false
    } else if trimmed.starts_with("ws://") {
        true
    } else {
        return Err(TransportError::Connect(
            "中继地址必须以 wss:// 或 ws:// 开头".into(),
        ));
    };
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or("");
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let host = extract_host(host_port);
    if host.is_empty() {
        return Err(TransportError::Connect("中继地址缺少有效主机名".into()));
    }
    let has_secret = extract_relay_token(trimmed).is_some() || authority.contains('@');
    if is_plain_ws && has_secret && !is_loopback_host(host) {
        return Err(TransportError::Connect(
            "非本机中继地址携带口令时必须使用 wss:// 加密传输".into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// 剥离中继地址上的查询参数与用户信息（如 `?token=...`），避免将 Hub 私有注册口令写入配对码或日志。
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
    let (base, query) = match normalized.split_once('?') {
        Some((b, q)) => (
            b.trim_end_matches('/'),
            Some(q.split('#').next().unwrap_or("")),
        ),
        None => (
            normalized
                .split('#')
                .next()
                .unwrap_or("")
                .trim_end_matches('/'),
            None,
        ),
    };
    let encoded_val = percent_encode_param(param_val);
    let mut out = format!("{base}/{route}?{param_key}={encoded_val}");
    if include_query
        && let Some(q) = query
        && !q.is_empty()
    {
        for pair in q.split('&') {
            if pair.is_empty() || pair.starts_with("token=") {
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
    let token = extract_relay_token(relay_url);
    let ws_url = build_relay_ws_url(relay_url, route, param_key, param_val, true)?;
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
            && k == "token"
            && !v.is_empty()
        {
            return Some(percent_decode_param(v));
        }
    }
    None
}

fn extract_host(host_port: &str) -> &str {
    if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.rsplit_once(':').map_or(host_port, |(h, _)| h)
    }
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
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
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
    fn relay_url_sanitizes_secret_token_for_pairing() {
        assert_eq!(
            sanitize_relay_url_for_pairing("wss://relay.example.com/?token=secret"),
            "wss://relay.example.com"
        );
        // token 走 Authorization Header，不再暴露在 URL 查询串中
        assert_eq!(
            build_relay_ws_url(
                "wss://relay.example.com/?token=secret&region=sg",
                "hub",
                "node_id",
                "hub-1",
                true
            )
            .expect("url"),
            "wss://relay.example.com/hub?node_id=hub-1&region=sg"
        );
        let req = build_relay_request(
            "wss://relay.example.com/?token=secret",
            "hub",
            "node_id",
            "hub-1",
        )
        .expect("req");
        assert_eq!(
            req.headers()
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer secret")
        );
        assert!(validate_relay_url("ws://relay.example.com/?token=secret").is_err());
        assert!(validate_relay_url("ws://127.0.0.1:39780/?token=secret").is_ok());
        assert_eq!(
            build_relay_ws_url(
                "wss://relay.example.com/?token=secret",
                "link",
                "node_id",
                "hub-1",
                false
            )
            .expect("url"),
            "wss://relay.example.com/link?node_id=hub-1"
        );
    }

    #[test]
    fn reject_non_ws_relay_urls() {
        assert!(validate_relay_url("https://example.com").is_err());
        assert!(validate_relay_url("wss://").is_err());
        assert!(validate_relay_url("wss://relay.example.com").is_ok());
    }
}
