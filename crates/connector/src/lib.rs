//! Link 共享连接引擎（Mac / Windows / Android / iOS 通用）。
//!
//! 负责用配对码添加 Hub、局域网优先连接、强心跳、秒级断线重连、按 `since_seq` 自动补齐遗漏事件与多 Hub 连接池。

mod bridge;
mod conn;
mod diagnose;
mod html_preview;
pub mod notify;
mod pool;
mod store;
mod store_fs;
mod traits;
mod util;

pub use bridge::{BRIDGE_EVENT_NAME, BridgeEventDto, HubClient, run_event_forwarder};
pub use conn::ConnectionProfile;
pub use diagnose::{NetworkDiagnostics, RouteProbeResult, RouteProbeStatus};
pub use html_preview::{
    HTML_PREVIEW_SCHEME, HtmlPreviewHandle, HtmlPreviewStore, build_http_preview_response,
};
pub use pool::HubPool;
pub use store::FileHubStore;
pub use traits::{
    ConnectionState, ConnectionVia, ConnectorError, HubConfig, HubEntry, HubEvent, HubNetworkPatch,
};
