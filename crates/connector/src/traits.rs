//! 原生连接引擎抽象接口（7 大交接点之一）。
//!
//! 将“连接与续传逻辑”和各操作系统的“凭据安全存储”“系统通知”彻底解耦。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use mesh_protocol::{Command, EventEnvelope, NoticeLevel, Reply, ServerInfo};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::broadcast;

/// 连接引擎统一错误。
#[derive(Debug, Error)]
pub enum ConnectorError {
    #[error("主机未找到: {0}")]
    HostNotFound(String),
    #[error("主机未连接: {0}")]
    Disconnected(String),
    #[error("鉴权失败: {0}")]
    Auth(String),
    #[error("请求超时: {0}")]
    Timeout(String),
    #[error("服务端返回错误 [{code}]: {message}")]
    Remote { code: String, message: String },
    #[error("传输异常: {0}")]
    Transport(String),
    #[error("凭据存储失败: {0}")]
    Credential(String),
}

/// 单台远程或本机主机的连接配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConfig {
    pub host_id: String,
    pub name: String,
    /// 本机或局域网 WebSocket 地址列表（优先尝试）。
    pub lan_urls: Vec<String>,
    /// 远程 WSS 中继地址（第 2 阶段局域网不通时自动回退）。
    pub relay_url: Option<String>,
    /// 已配对或本机管理令牌。
    pub token: Option<String>,
}

/// 主机当前连接状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected {
        server: ServerInfo,
        latest_seq: u64,
        latency_ms: Option<u64>,
    },
    Reconnecting {
        attempt: u32,
        last_error: String,
    },
}

/// 连接引擎对外发出的事件（携带所属主机 ID）。
#[derive(Debug, Clone)]
pub enum HostEvent {
    /// 某主机连接状态变化。
    StateChanged {
        host_id: String,
        state: ConnectionState,
    },
    /// 收到带序号的实时事件（已按 `seq` 去重保证有序）。
    Envelope {
        host_id: String,
        envelope: EventEnvelope,
    },
}

/// 主机连接池核心抽象接口。
#[async_trait]
pub trait HostConnector: Send + Sync {
    /// 注册并启动对某台主机的持久连接（含自动心跳与秒级重连）。
    async fn connect(&self, config: HostConfig) -> Result<(), ConnectorError>;
    /// 断开并移除指定主机。
    async fn disconnect(&self, host_id: &str) -> Result<(), ConnectorError>;
    /// 获取主机当前连接状态。
    async fn state(&self, host_id: &str) -> Option<ConnectionState>;
    /// 向指定主机发送强类型 RPC 指令并等待带超时的响应。
    async fn send_command(&self, host_id: &str, command: Command) -> Result<Reply, ConnectorError>;
    /// 订阅全部主机的实时事件与连接状态变更。
    fn subscribe(&self) -> broadcast::Receiver<HostEvent>;
}

/// 平台凭据安全存储抽象（桌面钥匙串 / Android Keystore / 内存测试实现）。
pub trait CredentialStore: Send + Sync {
    fn save_token(&self, host_id: &str, token: &str) -> Result<(), ConnectorError>;
    fn load_token(&self, host_id: &str) -> Result<Option<String>, ConnectorError>;
    fn remove_token(&self, host_id: &str) -> Result<(), ConnectorError>;
}

/// 内存凭据实现（供单元测试与 CLI 临时连接使用）。
#[derive(Debug, Default)]
pub struct MemoryCredentialStore {
    tokens: Mutex<HashMap<String, String>>,
}

impl CredentialStore for MemoryCredentialStore {
    fn save_token(&self, host_id: &str, token: &str) -> Result<(), ConnectorError> {
        let mut guard = self
            .tokens
            .lock()
            .map_err(|_| ConnectorError::Credential("凭据锁异常".into()))?;
        guard.insert(host_id.to_owned(), token.to_owned());
        Ok(())
    }

    fn load_token(&self, host_id: &str) -> Result<Option<String>, ConnectorError> {
        let guard = self
            .tokens
            .lock()
            .map_err(|_| ConnectorError::Credential("凭据锁异常".into()))?;
        Ok(guard.get(host_id).cloned())
    }

    fn remove_token(&self, host_id: &str) -> Result<(), ConnectorError> {
        let mut guard = self
            .tokens
            .lock()
            .map_err(|_| ConnectorError::Credential("凭据锁异常".into()))?;
        guard.remove(host_id);
        Ok(())
    }
}

/// 系统通知发送抽象（由桌面端与移动端原生壳各自实现）。
pub trait Notifier: Send + Sync {
    fn notify(&self, title: &str, body: &str, level: NoticeLevel, session_id: Option<&str>);
}
