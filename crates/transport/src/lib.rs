//! MeshAgent 传输层入口。
//!
//! 统一提供客户端拨号（`Dialer` / `MeshDialer`）、服务端监听（`LanListener` / `WssListener`）、
//! Noise XX 端到端加密、配对码编解码以及与盲转中继共享的底层安全原语。

pub mod crypto;
pub mod lan;
pub mod mesh;
pub mod pairing;
pub mod shared;
pub mod traits;
mod ws;
pub mod wss;

pub use crypto::{NoiseKeypair, decode_public_key};
pub use lan::{LanListener, detect_lan_addrs, is_allowed_lan_ip, lan_url};
pub use mesh::MeshDialer;
pub use pairing::{PAIRING_PREFIX, PairingError, PairingPayload};
pub use traits::{Channel, Dialer, Endpoint, Listener, TransportError};
pub use wss::{WssListener, sanitize_relay_url_for_pairing, validate_relay_url};
