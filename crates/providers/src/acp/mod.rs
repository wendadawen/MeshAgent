//! 标准 ACP（Agent Client Protocol）常驻会话引擎。
//!
//! Antigravity (`agy acp`) 等标准 ACP CLI 只需实现极薄的
//! `AcpAdapter` 即可复用非泛型常驻热进程、流式推流、图片输入、交互审批、打断与断线自愈。

pub(crate) mod conn;
pub(crate) mod elicitation;
pub(crate) mod map;
pub(crate) mod models;
mod parameters;
mod prompt;
mod question_flow;
pub(crate) mod session;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use mesh_protocol::{ExternalMcpServer, ProviderInfo, ProviderKind};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc};

use crate::traits::{
    DriverEvent, DriverSession, ProviderError, ProviderQuotaSnapshot, SessionLaunchSpec,
};

#[cfg(test)]
mod elicitation_tests;
#[cfg(test)]
mod upgrade_tests;

pub(crate) use models::AcpModel;

/// 各 ACP 厂商只需实现的极薄差异适配接口。
#[async_trait]
pub(crate) trait AcpAdapter: Send + Sync + 'static {
    /// 厂商标识。
    fn kind(&self) -> ProviderKind;
    /// 是否优先使用标准 ACP `configOptions`（`session/set_config_option`）进行参数化模型选择。
    fn parameterized_picker(&self) -> bool {
        false
    }
    /// 探测本机 CLI 可用状态、版本号与可选模型族列表，同时返回原始 ACP 模型清单供冷恢复回退缓存。
    async fn probe(&self) -> (ProviderInfo, Vec<AcpModel>);
    /// 探测本机官方额度快照（默认空快照，各 ACP 厂商按需覆盖）。
    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        ProviderQuotaSnapshot::default()
    }
    /// 返回常驻 ACP 启动命令（可执行文件路径与参数）。
    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError>;
    /// 返回拉起常驻 ACP 子进程时附加的环境变量。
    fn launch_env(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// 生成附加到 `session/new` / `session/load` / `session/resume` 的厂商扩展 `_meta`。
    fn session_meta(
        &self,
        _init_result: &Value,
        _mcp_servers: &[ExternalMcpServer],
    ) -> Option<Value> {
        None
    }
    /// 判断本次握手连接是否支持运行中直接追加 `session/prompt` 原生插话。
    fn supports_native_steer(&self, _init_result: &Value) -> bool {
        false
    }
    /// 是否支持原生 `/compact` 斜杠压缩指令（如 `agy acp`）；不支持时明确返回不支持。
    fn native_compact(&self) -> bool {
        false
    }
}

/// 非泛型通用 ACP `SessionDriver`，统一托管原始模型缓存，避免多厂商重复单态化整套引擎。
pub(crate) struct AcpDriver {
    adapter: Arc<dyn AcpAdapter>,
    raw_models: Arc<Mutex<Vec<AcpModel>>>,
}

impl AcpDriver {
    pub(crate) fn from_adapter(adapter: impl AcpAdapter) -> Self {
        Self {
            adapter: Arc::new(adapter),
            raw_models: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub(crate) fn kind(&self) -> ProviderKind {
        self.adapter.kind()
    }

    pub(crate) async fn probe(&self) -> ProviderInfo {
        let (info, raw) = self.adapter.probe().await;
        if !raw.is_empty() {
            *self.raw_models.lock().await = raw;
        }
        info
    }

    pub(crate) async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        self.adapter.probe_quota().await
    }

    pub(crate) async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let _ = self.adapter.launch_command()?;
        let (handle, rx) = session::AcpSession::open(
            Arc::clone(&self.adapter),
            Arc::clone(&self.raw_models),
            spec,
        )?;
        Ok((Box::new(handle), rx))
    }
}

/// 为具体 ACP 厂商声明极薄对外驱动类型，避免在各厂商模块复制 `impl SessionDriver` 转发样板。
macro_rules! define_acp_driver {
    ($doc:literal, $name:ident, $adapter:expr) => {
        #[doc = $doc]
        pub struct $name(crate::acp::AcpDriver);

        impl $name {
            pub fn new() -> Self {
                Self(crate::acp::AcpDriver::from_adapter($adapter))
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        #[async_trait::async_trait]
        impl crate::traits::SessionDriver for $name {
            fn kind(&self) -> mesh_protocol::ProviderKind {
                self.0.kind()
            }

            async fn probe(&self) -> mesh_protocol::ProviderInfo {
                self.0.probe().await
            }

            async fn probe_quota(&self) -> crate::traits::ProviderQuotaSnapshot {
                self.0.probe_quota().await
            }

            async fn open(
                &self,
                spec: crate::traits::SessionLaunchSpec,
            ) -> Result<
                (
                    Box<dyn crate::traits::DriverSession>,
                    tokio::sync::mpsc::UnboundedReceiver<crate::traits::DriverEvent>,
                ),
                crate::traits::ProviderError,
            > {
                self.0.open(spec).await
            }
        }
    };
}

pub(crate) use define_acp_driver;
