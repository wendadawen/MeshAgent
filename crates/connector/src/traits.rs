//! 原生连接引擎抽象接口（7 大交接点之一）。
//!
//! 将“连接与续传逻辑”和各操作系统的“Hub 列表与凭证保存”彻底解耦。

use std::sync::Mutex;

use std::fmt;

use async_trait::async_trait;
use mesh_protocol::{Command, ErrorCode, ErrorPayload, EventEnvelope, Reply, ServerInfo};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::broadcast;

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

fn default_true() -> bool {
    true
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
    /// 同网络时优先尝试局域网直连（默认开启）。
    #[serde(default = "default_true")]
    pub lan_first: bool,
    /// 局域网不可达时允许回退到 WSS 中继（默认开启）。
    #[serde(default = "default_true")]
    pub use_relay: bool,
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
            .field("lan_first", &self.lan_first)
            .field("use_relay", &self.use_relay)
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
    pub lan_first: bool,
    pub use_relay: bool,
}

impl From<&HubConfig> for HubEntry {
    fn from(hub: &HubConfig) -> Self {
        Self {
            hub_id: hub.hub_id.clone(),
            name: hub.name.clone(),
            lan_urls: hub.lan_urls.clone(),
            relay_url: hub.relay_url.clone(),
            lan_first: hub.lan_first,
            use_relay: hub.use_relay,
        }
    }
}

/// 修改本端保存的 Hub 连接偏好补丁（桌面与移动端共用）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubNetworkPatch {
    pub lan_first: Option<bool>,
    pub use_relay: Option<bool>,
    pub relay_url: Option<String>,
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
    Connected {
        server: ServerInfo,
        latest_seq: u64,
        latency_ms: Option<u64>,
        #[serde(default)]
        via: ConnectionVia,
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
}

/// Hub 连接池核心抽象接口。
#[async_trait]
pub trait HubConnector: Send + Sync {
    /// 注册并启动对某个 Hub 的持久连接（含自动心跳与秒级重连）。
    async fn connect(&self, config: HubConfig) -> Result<(), ConnectorError>;
    /// 断开并移除指定 Hub。
    async fn disconnect(&self, hub_id: &str) -> Result<(), ConnectorError>;
    /// 获取指定 Hub 当前连接状态。
    async fn state(&self, hub_id: &str) -> Option<ConnectionState>;
    /// 向指定 Hub 发送强类型 RPC 指令并等待带超时的响应。
    async fn send_command(&self, hub_id: &str, command: Command) -> Result<Reply, ConnectorError>;
    /// 订阅全部 Hub 的实时事件与连接状态变更。
    fn subscribe(&self) -> broadcast::Receiver<HubEvent>;
}

/// Link 本地保存的 Hub 列表与凭证（桌面端私有文件 / 移动端安全存储 / 内存测试实现）。
pub trait HubStore: Send + Sync {
    /// 按添加顺序列出已保存的 Hub。
    fn list(&self) -> Result<Vec<HubConfig>, ConnectorError>;
    /// 新增或更新（同一 `hub_id` 原位替换）。
    fn save(&self, hub: &HubConfig) -> Result<(), ConnectorError>;
    fn remove(&self, hub_id: &str) -> Result<(), ConnectorError>;
    /// 锁内原子更新单个已保存 Hub 的局部字段（闭包返回 `true` 才写盘），杜绝并发读-改-写丢失更新。
    fn mutate_hub(
        &self,
        hub_id: &str,
        change: Box<dyn FnOnce(&mut HubConfig) -> bool + Send>,
    ) -> Result<Option<HubConfig>, ConnectorError> {
        let Some(mut hub) = self.list()?.into_iter().find(|item| item.hub_id == hub_id) else {
            return Ok(None);
        };
        if change(&mut hub) {
            self.save(&hub)?;
        }
        Ok(Some(hub))
    }
}

/// 内存实现（供单元测试使用）。
#[derive(Debug, Default)]
pub struct MemoryHubStore {
    hubs: Mutex<Vec<HubConfig>>,
}

impl MemoryHubStore {
    fn hubs(&self) -> Result<std::sync::MutexGuard<'_, Vec<HubConfig>>, ConnectorError> {
        self.hubs
            .lock()
            .map_err(|_| ConnectorError::Store("Hub 列表锁异常".into()))
    }
}

impl HubStore for MemoryHubStore {
    fn list(&self) -> Result<Vec<HubConfig>, ConnectorError> {
        Ok(self.hubs()?.clone())
    }

    fn save(&self, hub: &HubConfig) -> Result<(), ConnectorError> {
        upsert_hub(&mut *self.hubs()?, hub.clone());
        Ok(())
    }

    fn remove(&self, hub_id: &str) -> Result<(), ConnectorError> {
        self.hubs()?.retain(|hub| hub.hub_id != hub_id);
        Ok(())
    }

    fn mutate_hub(
        &self,
        hub_id: &str,
        change: Box<dyn FnOnce(&mut HubConfig) -> bool + Send>,
    ) -> Result<Option<HubConfig>, ConnectorError> {
        let mut hubs = self.hubs()?;
        let Some(target) = hubs.iter_mut().find(|item| item.hub_id == hub_id) else {
            return Ok(None);
        };
        let _ = change(target);
        Ok(Some(target.clone()))
    }
}

/// 同一 Hub 原位替换，新 Hub 追加到末尾（各平台实现共用）。
pub fn upsert_hub(hubs: &mut Vec<HubConfig>, hub: HubConfig) {
    match hubs.iter_mut().find(|item| item.hub_id == hub.hub_id) {
        Some(existing) => *existing = hub,
        None => hubs.push(hub),
    }
}

/// 当 Hub 远端名称发生变化时，原子同步刷新本地 `HubStore` 中的持久化名称（无变化时不写盘）。
pub fn sync_hub_name(
    store: &dyn HubStore,
    hub_id: &str,
    name: &str,
) -> Result<bool, ConnectorError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    let next = trimmed.to_owned();
    let changed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = std::sync::Arc::clone(&changed);
    let _ = store.mutate_hub(
        hub_id,
        Box::new(move |hub| {
            if hub.name == next {
                return false;
            }
            hub.name = next;
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
            true
        }),
    )?;
    Ok(changed.load(std::sync::atomic::Ordering::Relaxed))
}
