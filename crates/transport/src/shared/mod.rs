//! 传输层与 WSS 盲转中继共用的最小安全原语：控制信令、限额流、WebSocket 分片配置、IP 归一化与退避工具。

mod defer_close;
mod net;
mod stream;
mod ws_frame;

use serde::{Deserialize, Serialize};

pub use defer_close::{
    DeferCloseControl, DeferCloseGuard, DeferCloseStream, MAX_WS_CLOSE_FRAME_BYTES,
    find_http_header_end, is_valid_close_frame, parse_ws_header_need, parse_ws_payload_len,
};
#[cfg(feature = "full")]
pub use net::jitter_backoff;
pub use net::{
    MAX_RELAY_ID_LEN, PerIpCounter, PerIpPermit, is_valid_relay_id, normalize_ip, percent_decode,
    percent_decode_strict, unmap_ipv4, wait_watch_true,
};
pub use stream::{FrameReadBuf, LimitedStream, accept_tcp, configure_tcp_keepalive};
#[cfg(feature = "full")]
pub(crate) use ws_frame::send_fragmented_with_progress;
pub use ws_frame::{
    CONTROL_WS_MESSAGE_BYTES, MAX_WS_FRAME_BYTES, MAX_WS_MESSAGE_BYTES, WS_MESSAGE_TIMEOUT,
    WS_WRITE_TIMEOUT, control_ws_config, send_fragmented, ws_config,
};

/// `/hub` 控制通道下行通知。原有 `accept` 保持原样，`unlock_ack` 仅在解除读限额后确认成功。
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayControlNotice {
    Accept { conn_id: String },
    UnlockAck { conn_id: String, ok: bool },
}

/// 已认证 Hub 经 `/hub` 发送的控制指令。
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubCommand {
    Unlock { conn_id: String },
}
