//! 厂商驱动注册表：按 `ProviderKind` 统一查找与探测全部已接入 Agent。

use std::collections::HashMap;
use std::sync::Arc;

use mesh_protocol::{ProviderInfo, ProviderKind};

use crate::traits::SessionDriver;

/// 会话驱动注册表（仅依赖抽象 `SessionDriver`，不耦合具体厂商实现）。
#[derive(Default)]
pub struct ProviderRegistry {
    drivers: HashMap<ProviderKind, Arc<dyn SessionDriver>>,
    order: Vec<ProviderKind>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册一个厂商会话驱动。
    pub fn register(&mut self, driver: Arc<dyn SessionDriver>) {
        let kind = driver.kind();
        if !self.drivers.contains_key(&kind) {
            self.order.push(kind);
        }
        self.drivers.insert(kind, driver);
    }

    /// 按厂商标识获取驱动。
    pub fn get(&self, kind: ProviderKind) -> Option<Arc<dyn SessionDriver>> {
        self.drivers.get(&kind).cloned()
    }

    /// 依次探测全部已注册厂商的可用性与模型列表。
    pub async fn probe_all(&self) -> Vec<ProviderInfo> {
        let mut list = Vec::with_capacity(self.order.len());
        for kind in &self.order {
            if let Some(driver) = self.drivers.get(kind) {
                list.push(driver.probe().await);
            }
        }
        list
    }
}
