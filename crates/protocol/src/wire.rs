//! 单条双工连接上的统一帧协议（本机、局域网、WSS 中继与未来 P2P 完全同构）。

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::command::{Command, RpcResult};
use crate::error::ErrorPayload;
use crate::event::EventEnvelope;
use crate::model::{LinkInfo, ServerInfo};

/// 当前通信协议版本号（v5 起启用加密前 Zstd 明文帧压缩）。
pub const PROTOCOL_VERSION: u16 = 6;

/// 客户端发往服务端的帧。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub enum ClientFrame {
    /// 建连后首帧握手：携带 Link 凭证与上次收到的最新序号。
    Hello {
        protocol_version: u16,
        /// 已配对 Link 的凭证；配对前仅允许发送 `RedeemPairingCode`。
        #[serde(default)]
        token: Option<String>,
        /// 若携带，服务端握手成功后自动推送 `(since_seq, latest_seq]` 补齐断线遗漏事件。
        #[serde(
            default,
            deserialize_with = "crate::serde_util::deserialize_opt_safe_u64"
        )]
        since_seq: Option<u64>,
    },
    /// 发起一条 RPC 指令。
    Request { id: u64, command: Command },
    /// 凭证落盘后在本次加密配对通道确认。仅同一固定公钥的旧凭证可被替换。
    PairingSaved {
        token: String,
        previous_token: Option<String>,
    },
    /// 客户端心跳探测。
    Heartbeat { ts: i64 },
}

impl fmt::Debug for ClientFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hello {
                protocol_version,
                token,
                since_seq,
            } => f
                .debug_struct("Hello")
                .field("protocol_version", protocol_version)
                .field("token", &token.as_ref().map(|_| "[REDACTED]"))
                .field("since_seq", since_seq)
                .finish(),
            Self::Request { id, command } => f
                .debug_struct("Request")
                .field("id", id)
                .field("command", command)
                .finish(),
            Self::PairingSaved { .. } => f.write_str("PairingSaved([REDACTED])"),
            Self::Heartbeat { ts } => f.debug_struct("Heartbeat").field("ts", ts).finish(),
        }
    }
}

/// 服务端发往客户端的帧。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub enum ServerFrame {
    /// 握手成功确认，返回节点信息、当前 Link 信息、当前最新事件序号与实时局域网地址。
    Welcome {
        protocol_version: u16,
        server: ServerInfo,
        #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
        latest_seq: u64,
        #[serde(default)]
        link: Option<LinkInfo>,
        /// Hub 当前实时非回环局域网地址列表（`host:port`），供已认证 Link 自动同步并回切直连。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        lan_addrs: Vec<String>,
    },
    /// Hub 拒绝或终止本连接（凭证失效、协议版本不一致等），随后关闭连接。
    Rejected { error: ErrorPayload },
    /// 对指定 `Request.id` 的响应。
    Response { id: u64, result: RpcResult },
    /// 实时推送的带序号事件（含重连补齐事件）。
    Event { envelope: EventEnvelope },
    /// 补齐超预算或客户端游标失配时下发的显式重同步信号，通知客户端推进水位并重拉权威快照。
    StreamResync {
        #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
        latest_seq: u64,
    },
    /// 心跳回应（宿主机局域网地址变化时增量附带最新非回环地址，稳态零额外开销）。
    HeartbeatAck {
        ts: i64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        lan_addrs: Vec<String>,
    },
}
