//! MeshAgent 传输层入口。
//!
//! - `relay-core` 特性仅暴露与 WSS 盲转中继共享的最小安全原语（`shared`）。
//! - 默认 `full` 特性提供完整客户端拨号（`Dialer` / `MeshDialer`）、服务端监听（`LanListener` / `WssListener`）、
//!   Noise XX 端到端加密与配对码编解码。

#[cfg(feature = "full")]
mod codec;
#[cfg(feature = "full")]
mod crypto;
#[cfg(feature = "full")]
mod lan;
#[cfg(feature = "full")]
mod pairing;
#[cfg(feature = "relay-core")]
pub mod shared;
#[cfg(feature = "full")]
mod traits;
#[cfg(feature = "full")]
mod ws;
#[cfg(feature = "full")]
mod ws_tls;
#[cfg(feature = "full")]
mod wss;

#[cfg(feature = "full")]
pub use crypto::{NoiseKeypair, decode_public_key};
#[cfg(feature = "full")]
pub use lan::{
    LAN_DISCOVERY_PORT, LanDiscoveryResponder, LanListener, detect_lan_addrs,
    discover_hub_lan_urls, filter_remote_lan_addrs, is_loopback_lan_url, lan_url,
    normalize_remote_lan_ws_url,
};
#[cfg(feature = "full")]
pub use pairing::{LINK_NAME_MAX_CHARS, PAIRING_PREFIX, PairingPayload, has_forbidden_name_char};
#[cfg(feature = "full")]
pub use traits::{Channel, Dialer, Endpoint, Listener, TransportError};
#[cfg(feature = "full")]
pub use wss::{WssListener, sanitize_relay_url_for_pairing, validate_relay_url};

/// Link 端默认拨号器：按 `Endpoint` 类型自动路由局域网直连或远程 WSS 中继，全程 Noise XX 加密。
#[cfg(feature = "full")]
#[derive(Debug, Default, Clone, Copy)]
pub struct MeshDialer;

#[cfg(feature = "full")]
#[async_trait::async_trait]
impl Dialer for MeshDialer {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
        match endpoint {
            Endpoint::LanWs {
                url,
                expected_pub_key,
            } => lan::connect_lan(url, expected_pub_key.as_deref()).await,
            Endpoint::WssRelay {
                relay_url,
                node_id,
                expected_pub_key,
            } => wss::connect_wss(relay_url, node_id, expected_pub_key.as_deref(), None).await,
        }
    }

    async fn discover_lan_urls(&self, node_id: &str, timeout: std::time::Duration) -> Vec<String> {
        lan::discover_hub_lan_urls(node_id, timeout).await
    }
}
