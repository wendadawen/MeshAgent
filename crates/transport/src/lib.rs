//! MeshAgent 传输层入口。
//!
//! 统一提供抽象接口、Noise XX 端到端加密、局域网直连与远程 WSS 中继实现。

pub mod crypto;
pub mod lan;
pub mod mesh;
pub mod traits;
mod ws;
pub mod wss;

pub use crypto::{NoiseKeypair, decode_public_key};
pub use lan::{LanTransport, detect_lan_addrs, lan_url};
pub use mesh::MeshTransport;
pub use traits::{
    Channel, Endpoint, FrameCipher, Listener, PlainCipher, Transport, TransportError,
};
pub use wss::{WssTransport, sanitize_relay_url_for_pairing, validate_relay_url};
