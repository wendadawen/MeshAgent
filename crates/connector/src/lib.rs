//! 原生客户端共享连接引擎（Mac / Windows / Android / iOS / CLI 通用）。
//!
//! 负责局域网优先连接、强心跳、秒级断线重连、按 `since_seq` 自动补齐遗漏事件与多主机连接池。

pub mod link;
pub mod pool;
pub mod traits;

pub use pool::HostPool;
pub use traits::{
    ConnectionState, ConnectorError, CredentialStore, HostConfig, HostConnector, HostEvent,
    MemoryCredentialStore, Notifier,
};
