//! MeshAgent 极简 WSS 盲转中继库入口。

mod guard;
mod pipe;
pub mod relay;

pub use relay::{RelayConfig, serve};
