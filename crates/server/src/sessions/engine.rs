//! 会话引擎共享依赖：存储、厂商注册表与事件广播。

use std::sync::Arc;

use mesh_protocol::{Event, EventEnvelope, Session};
use mesh_providers::ProviderRegistry;
use tokio::sync::broadcast;

use crate::sessions::manager::SessionError;
use crate::storage::{Store, StoreError};

/// 会话引擎在各子模块之间传递的只读依赖。
#[derive(Clone)]
pub(super) struct Engine {
    pub store: Arc<dyn Store>,
    pub providers: Arc<ProviderRegistry>,
    pub events: broadcast::Sender<EventEnvelope>,
}

pub(super) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub(super) fn map_store(err: StoreError) -> SessionError {
    match err {
        StoreError::NotFound(message) => SessionError::NotFound(message),
        other => SessionError::Storage(other.to_string()),
    }
}

pub(super) async fn persist(engine: &Engine, session: &Session) -> Result<(), SessionError> {
    engine.store.save_session(session).await.map_err(map_store)
}

/// 落盘一条事件并广播给已连接的客户端。
pub(super) async fn publish(
    engine: &Engine,
    session_id: Option<&str>,
    event: Event,
) -> Result<EventEnvelope, SessionError> {
    let envelope = engine
        .store
        .append_event(session_id, event)
        .await
        .map_err(map_store)?;
    let _ = engine.events.send(envelope.clone());
    Ok(envelope)
}
