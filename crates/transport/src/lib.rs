//! 可插拔加密通信传输层（服务端与原生客户端共用）。
//!
//! 本包仅负责“建立通道与收发字节帧”，不感知任何会话或业务逻辑。
//! 第 1 阶段实现本机/局域网直连（`lan`），后续无痛扩展 WSS 中继（`wss`）与 P2P（`p2p`）。

pub mod lan;
pub mod traits;

pub use lan::{LanTransport, lan_url};
pub use traits::{
    Channel, Endpoint, FrameCipher, Listener, PlainCipher, Transport, TransportError,
};
