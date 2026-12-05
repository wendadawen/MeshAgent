//! 标准 ACP（Agent Client Protocol）常驻会话引擎。
//!
//! 任何支持 ACP 的 CLI（Cursor `agent acp`、Gemini `gemini --acp` 等）只需实现极薄的
//! `AcpAdapter` 即可直接复用常驻进程、流式事件、交互式审批、打断与断线自愈能力。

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
    /// 探测本机 CLI 可用状态、版本号与可选模型列表。
    async fn probe(&self) -> ProviderInfo;
    /// 返回常驻 ACP 启动命令（可执行文件路径与参数）。
    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError>;
    /// 将请求模型 ID 映射到 ACP 服务端声明的真实 `modelId`。
    fn resolve_model(&self, requested: &str, available: &[AcpModel]) -> Option<String> {
        map::default_resolve_model(requested, available)
    }
    /// 该厂商支持的斜杠命令列表。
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
    /// 生成在终端中续聊指定会话的命令字符串。
    fn resume_command(&self, _external_id: &str, _cwd: &str) -> Option<String> {
        None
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
        // 先确认可执行文件存在，避免打开无效会话。
        let _ = self.adapter.launch_command()?;
        let (handle, rx) = session::AcpSession::open(Arc::clone(&self.adapter), spec)?;
        Ok((Box::new(handle), rx))
    }

    fn slash_commands(&self) -> Vec<SlashCommand> {
        self.adapter.slash_commands()
    }

    fn resume_command(&self, external_id: &str, cwd: &str) -> Option<String> {
        self.adapter.resume_command(external_id, cwd)
    }
}
