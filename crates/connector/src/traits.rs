//! 原生连接引擎核心数据结构与错误定义。
//!
//! 定义多 Hub 配置、连接状态快照、实时事件与统一错误映射，供桌面端与移动端共享。

use std::fmt;

use mesh_protocol::{ErrorCode, ErrorPayload, EventEnvelope, LinkInfo, ServerInfo};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 连接引擎统一错误。
#[derive(Debug, Error)]
pub enum ConnectorError {
    #[error("未找到该 Hub: {0}")]
    HubNotFound(String),
    #[error("Hub 未连接: {0}")]
    Disconnected(String),
    #[error("请求超时: {0}")]
    Timeout(String),
    #[error("Hub 返回错误: {0}")]
    Remote(ErrorPayload),
    #[error("传输异常: {0}")]
    Transport(String),
    #[error("配对码无效: {0}")]
    InvalidPairingCode(String),
    #[error("Hub 列表读写失败: {0}")]
    Store(String),
}

impl From<ConnectorError> for ErrorPayload {
    fn from(error: ConnectorError) -> Self {
        match error {
            ConnectorError::HubNotFound(_) => ErrorCode::HubNotFound.into(),
            ConnectorError::Disconnected(_) => ErrorCode::Disconnected.into(),
            ConnectorError::Timeout(_) => ErrorCode::Timeout.into(),
            ConnectorError::Remote(payload) => payload,
            ConnectorError::Transport(detail) => Self::new(ErrorCode::Transport, detail),
            ConnectorError::InvalidPairingCode(detail) => {
                Self::new(ErrorCode::PairingCodeInvalid, detail)
            }
            ConnectorError::Store(detail) => Self::new(ErrorCode::HubStore, detail),
        }
    }
}

/// 用户指定的连接策略。与实际建立的 ConnectionVia 区分，手动模式禁止跨链路回退。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    #[default]
    Auto,
    LanOnly,
    RelayOnly,
}

/// 当前生效的网络链路类型。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionVia {
    /// 同局域网或本机直连。
    #[default]
    Lan,
    /// 经由远程 WSS 中继转发。
    Relay,
}

/// 单台 Hub 的连接配置。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubConfig {
    pub hub_id: String,
    pub name: String,
    /// 本机或局域网 WebSocket 地址列表（优先尝试）。
    pub lan_urls: Vec<String>,
    /// 远程 WSS 中继地址（局域网不通时自动回退）。
    pub relay_url: Option<String>,
    /// Hub 静态公钥指纹（Base64），用于 Noise XX 防中间人校验。
    #[serde(default)]
    pub hub_pub_key: Option<String>,
    /// 配对换来的 Link 凭证。
    pub token: Option<String>,
    pub network_mode: NetworkMode,
}

impl HubConfig {
    /// 仅比较建链参数，Hub 改名不应重建健康连接。
    pub(crate) fn same_connection_target(&self, other: &Self) -> bool {
        self.hub_id == other.hub_id
            && self.lan_urls == other.lan_urls
            && self.relay_url == other.relay_url
            && self.hub_pub_key == other.hub_pub_key
            && self.token == other.token
            && self.network_mode == other.network_mode
    }
}

impl fmt::Debug for HubConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HubConfig")
            .field("hub_id", &self.hub_id)
            .field("name", &self.name)
            .field("lan_urls", &self.lan_urls)
            .field("relay_url", &self.relay_url)
            .field("hub_pub_key", &self.hub_pub_key)
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("network_mode", &self.network_mode)
            .finish()
    }
}

/// 面向前端与原生壳的脱敏 Hub 视图（绝不暴露 `token` 与内部私钥）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubEntry {
    pub hub_id: String,
    pub name: String,
    pub lan_urls: Vec<String>,
    pub relay_url: Option<String>,
    pub network_mode: NetworkMode,
}

impl From<&HubConfig> for HubEntry {
    fn from(hub: &HubConfig) -> Self {
        Self {
            hub_id: hub.hub_id.clone(),
            name: hub.name.clone(),
            lan_urls: hub.lan_urls.clone(),
            relay_url: hub.relay_url.clone(),
            network_mode: hub.network_mode,
        }
    }
}

fn deserialize_optional_nullable<'de, D>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

/// 修改本端保存的 Hub 连接偏好补丁（桌面与移动端共用）。
///
/// `relay_url` 区分三种语义：省略字段（`None`，保持不变）、显式 `null` 或空串（清空配置）、非空地址（校验并更新）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubNetworkPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_mode: Option<NetworkMode>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_nullable"
    )]
    pub relay_url: Option<Option<String>>,
}

/// Hub 当前连接状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ConnectionState {
    /// 未连接；`reason` 为 Hub 拒绝连接的原因（如凭证已被撤销），主动断开时为空。
    Disconnected {
        reason: Option<ErrorPayload>,
    },
    Connecting,
    #[serde(rename_all = "camelCase")]
    Connected {
        server: Box<ServerInfo>,
        latest_seq: u64,
        latency_ms: Option<u64>,
        via: ConnectionVia,
        /// 握手 `Welcome` 下发的本端 Link 信息（免去建连后额外一次 `CurrentLink` RTT）。
        link: Option<LinkInfo>,
        /// 当前底层传输连接代际号：每次新建连接握手成功及无感切链成功后单调递增。
        #[serde(default)]
        conn_gen: u64,
        /// 当前会话最新已知的局域网直连地址列表（随握手与心跳实时同步）。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        lan_urls: Vec<String>,
    },
    Reconnecting {
        attempt: u32,
    },
}

/// 连接引擎对外发出的事件（携带所属 Hub 编号）。
#[derive(Debug, Clone)]
pub enum HubEvent {
    /// 某个 Hub 的连接状态变化。
    StateChanged {
        hub_id: String,
        state: ConnectionState,
    },
    /// 收到带序号的实时事件（已按 `seq` 去重保证有序）。
    Envelope {
        hub_id: String,
        envelope: EventEnvelope,
    },
    /// 服务端显式下发重同步信号（补齐超预算或游标越界），水位已对齐至 `latest_seq`。
    StreamLagged { hub_id: String, latest_seq: u64 },
}
