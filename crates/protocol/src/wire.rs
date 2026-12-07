//! 单条双工连接上的统一帧协议（本机、局域网、WSS 中继与未来 P2P 完全同构）。

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::command::{Command, RpcResult};
use crate::error::ErrorPayload;
use crate::event::EventEnvelope;
use crate::model::{LinkInfo, ServerInfo};

/// 当前通信协议版本号。
pub const PROTOCOL_VERSION: u16 = 3;

/// 客户端发往服务端的帧。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub enum ClientFrame {
    /// 建连后首帧握手：携带 Link 凭证与上次收到的最新序号。
    Hello {
        protocol_version: u16,
        /// 已配对 Link 的凭证；配对前仅允许发送 `RedeemPairingCode`。
        token: Option<String>,
        /// 若携带，服务端握手成功后自动推送 `(since_seq, latest_seq]` 补齐断线遗漏事件。
        #[ts(type = "number | null")]
        since_seq: Option<u64>,
    },
    /// 发起一条 RPC 指令。
    Request {
        #[ts(type = "number")]
        id: u64,
        command: Command,
    },
    /// 客户端心跳探测。
    Heartbeat {
        #[ts(type = "number")]
        ts: i64,
    },
}

/// 服务端发往客户端的帧。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub enum ServerFrame {
    /// 握手成功确认，返回节点信息、当前 Link 信息与当前最新事件序号。
    Welcome {
        protocol_version: u16,
        server: ServerInfo,
        #[ts(type = "number")]
        latest_seq: u64,
        #[serde(default)]
        link: Option<LinkInfo>,
    },
    /// Hub 拒绝或终止本连接（凭证失效、协议版本不一致等），随后关闭连接。
    Rejected { error: ErrorPayload },
    /// 对指定 `Request.id` 的响应。
    Response {
        #[ts(type = "number")]
        id: u64,
        result: RpcResult,
    },
    /// 实时推送的带序号事件（含重连补齐事件）。
    Event { envelope: EventEnvelope },
    /// 心跳回应。
    HeartbeatAck {
        #[ts(type = "number")]
        ts: i64,
    },
}
