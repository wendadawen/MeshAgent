//! 厂商驱动层 3+1 核心抽象接口（7 大交接点之一）。
//!
//! 职责彻底拆分为 4 个互不耦合的小接口：
//! 1. `SessionDriver`：会话执行与标准化事件流（第 1 期实现 Cursor / Mock）；
//! 2. `AccountProvider`：账号环境隔离与额度查询（第 1 期预留接口，第 3 期实现）；
//! 3. `CliInstaller`：CLI 探测、安装、升级与卸载（第 1 期预留接口，后续实现）；
//! 4. `EgressResolver`：独立代理桥与防国内直连保护（第 1 期预留接口，第 3 期实现）。

use std::path::PathBuf;

use async_trait::async_trait;
use mesh_protocol::{
    AccountProfile, ApprovalDecision, ExternalMcpServer, PermissionMode, ProviderInfo,
    ProviderKind, SlashCommand, TerminalSessionCandidate,
};
use thiserror::Error;
use tokio::sync::mpsc;

/// 厂商驱动统一错误。
#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("未找到可用的 Agent 驱动: {0}")]
    Unavailable(String),
    #[error("CLI 执行失败: {0}")]
    Process(String),
    #[error("当前驱动不支持该操作: {0}")]
    Unsupported(String),
    #[error("参数无效: {0}")]
    InvalidInput(String),
    #[error("网络出口或代理校验未通过: {0}")]
    EgressBlocked(String),
}

/// 启动或恢复底层 CLI 会话所需的完整上下文。
#[derive(Debug, Clone)]
pub struct SessionLaunchSpec {
    /// MeshAgent 侧会话 ID。
    pub session_id: String,
    /// 工作目录。
    pub cwd: PathBuf,
    /// 使用的模型 ID。
    pub model: String,
    /// 工具执行权限档位。
    pub permission: PermissionMode,
    /// 若恢复既有会话，携带底层 CLI 的会话 ID。
    pub external_id: Option<String>,
    /// 注入给子进程的隔离环境变量（已完成宿主机敏感变量清理）。
    pub env: Vec<(String, String)>,
    /// 透传给该会话的外部 MCP 服务清单。
    pub mcp_servers: Vec<ExternalMcpServer>,
}

/// 驱动向会话中心推送的标准化底层事件。
#[derive(Debug, Clone)]
pub enum DriverEvent {
    /// 底层 CLI 分配或确认的持久化会话 ID（落盘后供重启续聊）。
    ExternalId { external_id: String },
    /// 助手正文增量。
    TextDelta { text: String },
    /// 思考过程增量。
    ThinkingDelta { text: String },
    /// 工具调用开始。
    ToolStarted {
        call_id: String,
        name: String,
        input_summary: String,
    },
    /// 工具调用结束。
    ToolFinished {
        call_id: String,
        ok: bool,
        output_summary: String,
    },
    /// 请求人工审批工具执行。
    ApprovalRequested {
        approval_id: String,
        tool_name: String,
        summary: String,
        detail: Option<String>,
    },
    /// 上下文 token 用量更新。
    ContextUpdated { used: u64, limit: Option<u64> },
    /// 当前轮次结束。
    TurnFinished {
        ok: bool,
        error: Option<String>,
    },
}

/// 单个活跃驱动会话的控制句柄。
#[async_trait]
pub trait DriverSession: Send + Sync {
    /// 发送一轮用户输入并开始流式执行。
    async fn send_turn(&self, text: &str) -> Result<(), ProviderError>;
    /// 回复待决的工具审批请求。
    async fn respond_approval(
        &self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), ProviderError>;
    /// 打断当前正在执行的轮次。
    async fn interrupt(&self) -> Result<(), ProviderError>;
    /// 切换下一轮使用的模型。
    async fn set_model(&self, model: &str) -> Result<(), ProviderError>;
    /// 切换下一轮生效的权限档位。
    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError>;
    /// 触发上下文压缩（若厂商不支持则退化为压缩提示词或返回明确提示）。
    async fn compact(&self) -> Result<(), ProviderError>;
    /// 关闭并清理底层子进程资源。
    async fn stop(&self) -> Result<(), ProviderError>;
}

/// 核心接口 1：会话驱动抽象（每个 Agent 厂商只需实现此接口即可接入对话闭环）。
#[async_trait]
pub trait SessionDriver: Send + Sync {
    /// 厂商标识。
    fn kind(&self) -> ProviderKind;
    /// 探测本机 CLI 可用状态、版本号与可选模型列表。
    async fn probe(&self) -> ProviderInfo;
    /// 打开或恢复一个会话，返回控制句柄与标准事件流接收端。
    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError>;
    /// 返回该厂商支持的斜杠命令列表。
    fn slash_commands(&self) -> Vec<SlashCommand> {
        vec![SlashCommand {
            name: "/compact".into(),
            description: "压缩当前会话上下文".into(),
        }]
    }
    /// 扫描本机终端里可导入的历史会话（默认返回空）。
    async fn list_terminal_sessions(
        &self,
    ) -> Result<Vec<TerminalSessionCandidate>, ProviderError> {
        Ok(Vec::new())
    }
    /// 生成在终端中续聊指定会话的命令字符串。
    fn resume_command(&self, _external_id: &str, _cwd: &str) -> Option<String> {
        None
    }
}

/// 账号额度快照（预留给第 3 期 / 第 5 期账号额度展示）。
#[derive(Debug, Clone)]
pub struct QuotaSnapshot {
    pub plan_label: Option<String>,
    pub remaining_percent: Option<u8>,
    pub resets_at: Option<i64>,
}

/// 核心接口 2：账号环境隔离与额度查询（第 1 期冻结接口，第 3 期起按厂商实现）。
#[async_trait]
pub trait AccountProvider: Send + Sync {
    fn kind(&self) -> ProviderKind;
    /// 生成该账号启动 CLI 时应注入的隔离环境变量（清理宿主机敏感变量后注入）。
    async fn build_env(
        &self,
        profile: &AccountProfile,
    ) -> Result<Vec<(String, String)>, ProviderError>;
    /// 探测账号登录态与剩余额度。
    async fn probe_quota(&self, profile: &AccountProfile) -> Result<QuotaSnapshot, ProviderError>;
}

/// CLI 安装状态探测结果。
#[derive(Debug, Clone)]
pub struct CliProbe {
    pub installed: bool,
    pub binary_path: Option<PathBuf>,
    pub version: Option<String>,
}

/// 核心接口 3：CLI 探测、主动安装、升级与卸载（第 1 期冻结接口，后续按需实现）。
#[async_trait]
pub trait CliInstaller: Send + Sync {
    fn kind(&self) -> ProviderKind;
    async fn probe_cli(&self) -> CliProbe;
    async fn install(&self) -> Result<CliProbe, ProviderError>;
    async fn upgrade(&self) -> Result<CliProbe, ProviderError>;
    async fn uninstall(&self) -> Result<(), ProviderError>;
}

/// 代理出口策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressPolicy {
    /// 允许直连。
    AllowDirect,
    /// 禁止国内直连，必须经由可验证的代理出口。
    ProxyOnly,
}

/// 解析后的本机安全代理出口（真实代理凭证停留在内存中，不泄露给子进程）。
#[derive(Debug, Clone)]
pub struct ResolvedProxy {
    pub local_http_url: Option<String>,
    pub exit_country: Option<String>,
}

/// 核心接口 4：代理桥与防国内直连校验（第 1 期冻结接口，第 3 期落地）。
#[async_trait]
pub trait EgressResolver: Send + Sync {
    async fn resolve(
        &self,
        proxy_url: Option<&str>,
        policy: EgressPolicy,
    ) -> Result<ResolvedProxy, ProviderError>;
}
