//! 标准 ACP（Agent Client Protocol）常驻会话引擎。
//!
//! Cursor (`agent acp`)、Antigravity (`agy acp`) 等标准 ACP CLI 只需实现极薄的
//! `AcpAdapter` 即可复用常驻热进程、流式推流、图片输入、交互审批、打断与断线自愈。

pub(crate) mod conn;
pub(crate) mod map;
pub(crate) mod models;
mod parameters;
mod prompt;
pub(crate) mod session;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use mesh_protocol::{ErrorCode, ProviderInfo, ProviderKind};
use tokio::sync::mpsc;

use crate::traits::{
    DriverEvent, DriverSession, ProviderError, ProviderQuotaSnapshot, SessionDriver,
    SessionLaunchSpec,
};

pub(crate) use map::AcpModel;

/// 各 ACP 厂商只需实现的极薄差异适配接口。
#[async_trait]
pub(crate) trait AcpAdapter: Send + Sync + 'static {
    /// 厂商标识。
    fn kind(&self) -> ProviderKind;
    /// 是否协商参数化模型选择，未提供分项配置回执的旧版 CLI 仍走原来的变体接口。
    fn parameterized_picker(&self) -> bool {
        false
    }
    /// 探测本机 CLI 可用状态、版本号与可选模型族列表。
    async fn probe(&self) -> ProviderInfo;
    /// 探测本机官方额度快照（默认空快照，各 ACP 厂商按需覆盖）。
    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        ProviderQuotaSnapshot::default()
    }
    /// 返回常驻 ACP 启动命令（可执行文件路径与参数）。
    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError>;
    /// 部分 CLI 用最后一帧助手消息报告错误，而非返回 JSON-RPC 异常。
    fn terminal_error(&self, _chunk: &str) -> Option<ErrorCode> {
        None
    }
    /// 是否支持原生 `/compact` 斜杠压缩指令（如 `agy acp`）；不支持时明确返回不支持。
    fn native_compact(&self) -> bool {
        false
    }
    /// 返回最近一次 CLI 探测缓存的原始模型变体清单，供 `session/load` 冷恢复未返 `availableModels` 时回退解析。
    async fn cached_models(&self) -> Vec<AcpModel> {
        Vec::new()
    }
    /// 将「模型族 + 推理强度 + 快速档 + 思考模式 + 上下文窗口档位」映射到 ACP 服务端声明的真实 `modelId`。
    fn resolve_model(
        &self,
        requested: &str,
        effort: Option<&str>,
        fast: bool,
        thinking: bool,
        context_tier: Option<&str>,
        available: &[AcpModel],
    ) -> Option<String> {
        map::default_resolve_model(requested, effort, fast, thinking, context_tier, available)
    }
}

/// 基于任意 `AcpAdapter` 构造的通用 `SessionDriver`。
pub(crate) struct AcpDriver<A: AcpAdapter> {
    adapter: Arc<A>,
}

impl<A: AcpAdapter> AcpDriver<A> {
    pub(crate) fn from_adapter(adapter: A) -> Self {
        Self {
            adapter: Arc::new(adapter),
        }
    }
}

#[async_trait]
impl<A: AcpAdapter> SessionDriver for AcpDriver<A> {
    fn kind(&self) -> ProviderKind {
        self.adapter.kind()
    }

    async fn probe(&self) -> ProviderInfo {
        self.adapter.probe().await
    }

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        self.adapter.probe_quota().await
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let _ = self.adapter.launch_command()?;
        let (handle, rx) = session::AcpSession::open(Arc::clone(&self.adapter), spec)?;
        Ok((Box::new(handle), rx))
    }
}
