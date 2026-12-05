//! 确定性模拟驱动（占位骨架，由驱动子代理完整落地，用于真实进程 E2E 验证）。

use async_trait::async_trait;
use mesh_protocol::{ModelInfo, ProviderInfo, ProviderKind};
use tokio::sync::mpsc;

use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionDriver, SessionLaunchSpec};

/// 确定性模拟驱动实现。
#[derive(Debug, Default, Clone)]
pub struct MockDriver;

impl MockDriver {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl SessionDriver for MockDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }

    async fn probe(&self) -> ProviderInfo {
        ProviderInfo {
            kind: ProviderKind::Mock,
            label: "Mock (测试)".into(),
            available: true,
            version: Some("0.1.0".into()),
            models: vec![
                ModelInfo {
                    id: "mock-fast".into(),
                    label: "Mock Fast".into(),
                },
                ModelInfo {
                    id: "mock-pro".into(),
                    label: "Mock Pro".into(),
                },
            ],
            default_model: Some("mock-fast".into()),
        }
    }

    async fn open(
        &self,
        _spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        Err(ProviderError::Unavailable("Mock 驱动尚未实现".into()))
    }
}
