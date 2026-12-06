//! 远程 WSS 盲转中继传输实现（全程 Noise XX 端到端加密）。

mod listener;

use async_trait::async_trait;

use crate::crypto::{NoiseKeypair, handshake_initiator};
use crate::traits::{Channel, Endpoint, Listener, Transport, TransportError};
use crate::ws::WsChannel;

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
                let ws_url = build_relay_ws_url(relay_url, "link", "node_id", node_id, false)?;
                let (socket, _) = tokio_tungstenite::connect_async(&ws_url)
                    .await
                    .map_err(|err| TransportError::Connect(format!("{ws_url}: {err}")))?;
                let raw: Box<dyn Channel> =
                    Box::new(WsChannel::from_client(socket, format!("relay:{node_id}")));
                let kp = match &self.client_keypair {
                    Some(kp) => kp.clone(),
                    None => NoiseKeypair::generate()?,
                };
                let enc = handshake_initiator(raw, &kp, expected_pub_key.as_deref()).await?;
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

/// 校验并规范化中继地址（必须为 `ws://` 或 `wss://`）。
pub fn validate_relay_url(raw: &str) -> Result<String, TransportError> {
    let trimmed = raw.trim();
    if !(trimmed.starts_with("wss://") || trimmed.starts_with("ws://")) {
        return Err(TransportError::Connect(
            "中继地址必须以 wss:// 或 ws:// 开头".into(),
        ));
    }
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or("");
    let host = after_scheme.split(['/', '?']).next().unwrap_or("").trim();
    if host.is_empty() {
        return Err(TransportError::Connect("中继地址缺少有效主机名".into()));
    }
    Ok(trimmed.to_string())
}

/// 剥离中继地址上的查询参数（如 `?token=...`），避免将 Hub 私有注册口令写入配对码。
pub fn sanitize_relay_url_for_pairing(raw: &str) -> String {
    let base = raw.trim().split('?').next().unwrap_or("");
    base.trim_end_matches('/').to_string()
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
        Some((b, q)) => (b.trim_end_matches('/'), Some(q)),
        None => (normalized.trim_end_matches('/'), None),
    };
    let encoded_val = percent_encode_param(param_val);
    let mut out = format!("{base}/{route}?{param_key}={encoded_val}");
    if include_query
        && let Some(q) = query
        && !q.is_empty()
    {
        out.push('&');
        out.push_str(q);
    }
    Ok(out)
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
        assert_eq!(
            build_relay_ws_url(
                "wss://relay.example.com/?token=secret",
                "hub",
                "node_id",
                "hub-1",
                true
            )
            .expect("url"),
            "wss://relay.example.com/hub?node_id=hub-1&token=secret"
        );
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
