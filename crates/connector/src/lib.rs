//! Link 共享连接引擎（Mac / Windows / Android / iOS 通用）。
//!
//! 负责用配对码添加 Hub、局域网优先连接、强心跳、秒级断线重连、按 `since_seq` 自动补齐遗漏事件与多 Hub 连接池。

pub mod conn;
pub mod pool;
pub mod store;
pub mod traits;

pub use conn::ConnectionProfile;
pub use mesh_transport::{sanitize_relay_url_for_pairing, validate_relay_url};
pub use pool::HubPool;
pub use store::FileHubStore;
pub use traits::{
    ConnectionState, ConnectionVia, ConnectorError, HubConfig, HubConnector, HubEntry, HubEvent,
    HubNetworkPatch, HubStore, MemoryHubStore, NetworkMode, sync_hub_name, upsert_hub,
};
