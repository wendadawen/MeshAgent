//! 统一会话引擎（占位骨架，由服务端核心子代理完整落地）。

use std::sync::Arc;

use mesh_protocol::{EventEnvelope, ProviderKind};
use mesh_providers::ProviderRegistry;
use thiserror::Error;
use tokio::sync::broadcast;

use crate::storage::Store;

/// 会话层业务错误。
#[derive(Debug, Error)]
pub enum SessionError {
    #[error("会话不存在: {0}")]
    NotFound(String),
    #[error("厂商驱动不可用: {0}")]
    Provider(String),
    #[error("存储读写失败: {0}")]
    Storage(String),
    #[error("参数无效: {0}")]
    InvalidInput(String),
}

/// 统一会话管理器：负责会话起停、消息排队插话、审批、打断、切模型、压缩与事件持久化广播。
pub struct SessionManager {
    _store: Arc<dyn Store>,
    _providers: Arc<ProviderRegistry>,
    events_tx: broadcast::Sender<EventEnvelope>,
}

impl SessionManager {
    pub fn new(store: Arc<dyn Store>, providers: Arc<ProviderRegistry>) -> Self {
        let (events_tx, _) = broadcast::channel(512);
        Self {
            _store: store,
            _providers: providers,
            events_tx,
        }
    }

    /// 订阅全局带序号实时事件流。
    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.events_tx.subscribe()
    }

    /// 查询指定厂商已注册状态（占位方法，供编译检查）。
    pub fn has_provider(&self, kind: ProviderKind) -> bool {
        self._providers.get(kind).is_some()
    }
}
