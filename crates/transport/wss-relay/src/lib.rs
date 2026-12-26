//! MeshAgent 极简 WSS 盲转中继库入口。

mod frame_gate;
mod guard;
mod pipe;
mod quota;
mod relay;

pub use guard::ClientIpHeader;
pub use relay::{RelayConfig, serve, serve_with_shutdown};
