//! 标准 ACP（Agent Client Protocol）常驻会话引擎。
//!
//! Cursor (`agent acp`)、Antigravity (`agy acp`) 等标准 ACP CLI 只需实现极薄的
//! `AcpAdapter` 即可复用常驻热进程、流式推流、图片输入、交互审批、打断与断线自愈。

pub(crate) mod conn;
pub(crate) mod map;
pub(crate) mod session;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use mesh_protocol::{ProviderInfo, ProviderKind, SlashCommand};
use tokio::sync::mpsc;

use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionDriver, SessionLaunchSpec};

pub(crate) use map::AcpModel;

/// 各 ACP 厂商只需实现的极薄差异适配接口。
#[async_trait]
pub(crate) trait AcpAdapter: Send + Sync + 'static {
    /// 厂商标识。
    fn kind(&self) -> ProviderKind;
    /// 探测本机 CLI 可用状态、版本号与可选模型族列表。
    async fn probe(&self) -> ProviderInfo;
    /// 返回常驻 ACP 启动命令（可执行文件路径与参数）。
    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError>;
    /// 将「模型族 + 推理强度 + 快速档」映射到 ACP 服务端声明的真实 `modelId`。
    fn resolve_model(
        &self,
        requested: &str,
        effort: Option<&str>,
        fast: bool,
        available: &[AcpModel],
    ) -> Option<String> {
        map::default_resolve_model(requested, effort, fast, available)
    }
    /// 该厂商支持的通用斜杠命令列表。
    fn slash_commands(&self) -> Vec<SlashCommand> {
        vec![
            SlashCommand {
                name: "/compact".into(),
                description: "压缩当前会话上下文".into(),
            },
            SlashCommand {
                name: "/clear".into(),
                description: "清空当前对话上下文".into(),
            },
            SlashCommand {
                name: "/model".into(),
                description: "查看或切换模型".into(),
            },
            SlashCommand {
                name: "/help".into(),
                description: "显示可用斜杠命令".into(),
            },
        ]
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

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let _ = self.adapter.launch_command()?;
        let (handle, rx) = session::AcpSession::open(Arc::clone(&self.adapter), spec)?;
        Ok((Box::new(handle), rx))
    }

    fn slash_commands(&self) -> Vec<SlashCommand> {
        self.adapter.slash_commands()
    }
}
