//! Cursor CLI 驱动（占位骨架，由驱动子代理完整落地，支持 Grok 4.7 流式输出、续聊、切模型与终端互通）。

use async_trait::async_trait;
use mesh_protocol::{ProviderInfo, ProviderKind};
use tokio::sync::mpsc;

use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionDriver, SessionLaunchSpec};

/// Cursor CLI 驱动实现。
#[derive(Debug, Default, Clone)]
pub struct CursorDriver;

impl CursorDriver {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl SessionDriver for CursorDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Cursor
    }

    async fn probe(&self) -> ProviderInfo {
        ProviderInfo {
            kind: ProviderKind::Cursor,
            label: "Cursor".into(),
            available: false,
            version: None,
            models: Vec::new(),
            default_model: Some("grok-4.7-medium".into()),
        }
    }

    async fn open(
        &self,
        _spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        Err(ProviderError::Unavailable("Cursor 驱动尚未实现".into()))
    }
}
