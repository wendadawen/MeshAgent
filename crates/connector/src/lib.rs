//! Link 共享连接引擎（Mac / Windows / Android / iOS 通用）。
//!
//! 负责用配对码添加 Hub、局域网优先连接、强心跳、秒级断线重连、按 `since_seq` 自动补齐遗漏事件与多 Hub 连接池。

pub mod bridge;
pub mod conn;
mod frames;
pub mod html_preview;
pub mod notify;
pub mod pool;
pub mod store;
pub mod traits;

pub use bridge::{
    BRIDGE_EVENT_NAME, BridgeEventDto, HubClient, HubConnectionStateDto, run_event_forwarder,
};
pub use conn::ConnectionProfile;
pub use html_preview::{
    HTML_PREVIEW_CSP, HTML_PREVIEW_SCHEME, HtmlPreviewHandle, HtmlPreviewResponse,
    HtmlPreviewStore, build_http_preview_response, parse_preview_id,
};
pub use pool::HubPool;
pub use store::FileHubStore;
pub use traits::{
    ConnectionState, ConnectionVia, ConnectorError, HubConfig, HubEntry, HubEvent, HubNetworkPatch,
    NetworkMode,
};
