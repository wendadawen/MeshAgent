//! 标准 ACP（Agent Client Protocol）常驻会话引擎。
//!
//! Antigravity (`agy acp`) 等标准 ACP CLI 只需实现极薄的
//! `AcpAdapter` 即可复用非泛型常驻热进程、流式推流、图片输入、交互审批、打断与断线自愈。

pub(crate) mod conn;
pub(crate) mod elicitation;
mod elicitation_match;
mod inbound;
pub(crate) mod map;
mod model_sync;
pub(crate) mod models;
mod open_session;
mod parameters;
mod permission;
mod prompt;
mod question_flow;
pub(crate) mod session;
mod turn_drain;
mod turn_runner;
mod version;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use mesh_protocol::{ExternalMcpServer, ProviderInfo, ProviderKind};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc};

use crate::traits::{
    DriverEvent, DriverSession, ProviderError, ProviderQuotaSnapshot, SessionDriver,
    SessionLaunchSpec,
};

#[cfg(test)]
mod elicitation_tests;
#[cfg(test)]
mod fix2_tests;
#[cfg(test)]
mod inbound_tests;
#[cfg(test)]
mod regression_tests;
#[cfg(test)]
mod steer_race_tests;
#[cfg(test)]
mod upgrade_tests;

pub(crate) use models::AcpModel;

/// 各 ACP 厂商只需实现的极薄差异适配接口。
#[async_trait]
pub(crate) trait AcpAdapter: Send + Sync + 'static {
    /// 厂商标识。
    fn kind(&self) -> ProviderKind;
    /// 展示标签与协议名称（单一真源）。
    fn display_meta(&self) -> (&'static str, &'static str) {
        (self.kind().as_str(), "ACP")
    }
    /// 强制刷新前清空驱动私有冷却/节流缓存。
    async fn invalidate_probe_caches(&self) {}
    /// 仅清空额度探测缓存而不作废模型探测缓存或失败冷却。
    async fn invalidate_quota_caches(&self) {}
    /// 探测本机 CLI 可用状态、版本号与可选模型族列表，同时返回原始 ACP 模型清单供冷恢复回退缓存。
    async fn probe(&self) -> (ProviderInfo, Vec<AcpModel>);
    /// 探测本机官方额度快照（默认空快照，各 ACP 厂商按需覆盖）。
    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        ProviderQuotaSnapshot::default()
    }
    /// 返回常驻 ACP 启动命令（可执行文件路径与参数）。
    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError>;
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
}

/// 非泛型通用 ACP `SessionDriver`，统一托管原始模型缓存。
pub struct AcpDriver {
    adapter: Arc<dyn AcpAdapter>,
    raw_models: Arc<Mutex<Vec<AcpModel>>>,
    /// 单调递增探测代号：`invalidate_probe_caches` 与新 `probe` 均递增，防止旧探测覆盖新缓存。
    probe_epoch: Mutex<u64>,
}

impl AcpDriver {
    pub(crate) fn from_adapter(adapter: impl AcpAdapter) -> Self {
        Self {
            adapter: Arc::new(adapter),
            raw_models: Arc::new(Mutex::new(Vec::new())),
            probe_epoch: Mutex::new(0),
        }
    }
}

#[async_trait]
impl SessionDriver for AcpDriver {
    fn kind(&self) -> ProviderKind {
        self.adapter.kind()
    }

    fn display_meta(&self) -> (&'static str, &'static str) {
        self.adapter.display_meta()
    }

    async fn invalidate_probe_caches(&self) {
        {
            let mut epoch = self.probe_epoch.lock().await;
            *epoch = epoch.wrapping_add(1);
        }
        self.adapter.invalidate_probe_caches().await;
    }

    async fn invalidate_quota_caches(&self) {
        self.adapter.invalidate_quota_caches().await;
    }

    async fn probe(&self) -> ProviderInfo {
        let epoch = {
            let mut guard = self.probe_epoch.lock().await;
            *guard = guard.wrapping_add(1);
            *guard
        };
        let (info, raw) = self.adapter.probe().await;
        if !raw.is_empty() {
            let cur = self.probe_epoch.lock().await;
            if *cur == epoch {
                *self.raw_models.lock().await = raw;
            }
        }
        info
    }

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        self.adapter.probe_quota().await
    }

    async fn open(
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
