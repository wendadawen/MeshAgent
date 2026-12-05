//! 厂商驱动层 3+1 核心抽象接口（7 大交接点之一）。
//!
//! 职责彻底拆分为 4 个互不耦合的小接口：
//! 1. `SessionDriver`：会话执行与标准化事件流（Cursor / Antigravity / Codex / Claude / Mock）；
//! 2. `AccountProvider`：账号环境隔离与额度查询（第 3 期实现）；
//! 3. `CliInstaller`：CLI 探测、安装、升级与卸载（后续按需实现）；
//! 4. `EgressResolver`：独立代理桥与防国内直连保护（第 3 期实现）。

use std::path::PathBuf;

use async_trait::async_trait;
use mesh_protocol::{
    AccountProfile, ApprovalDecision, ExternalMcpServer, ImageAttachment, PermissionMode,
    ProviderInfo, ProviderKind, QuestionOption, SlashCommand, TurnUsage,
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

/// 单轮用户输入（正文 + 可选图片附件）。
#[derive(Debug, Clone, Default)]
pub struct TurnInput {
    pub text: String,
    pub images: Vec<ImageAttachment>,
}

impl TurnInput {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
        }
    }
}

/// 启动或恢复底层 CLI 会话所需的完整上下文。
#[derive(Debug, Clone)]
pub struct SessionLaunchSpec {
    /// MeshAgent 侧会话 ID。
    pub session_id: String,
    /// 实际运行工作目录（无项目会话由服务端分配独立沙箱目录）。
    pub cwd: PathBuf,
    /// 使用的模型族 ID。
    pub model: String,
    /// 推理强度档位（若模型支持）。
    pub effort: Option<String>,
    /// 是否开启快速档。
    pub fast: bool,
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
    /// 底层 CLI 分配或确认的持久化会话 ID（落盘后供休眠与重启自动续聊）。
    ExternalId { external_id: String },
    /// 助手正文增量。
    TextDelta { text: String },
    /// 思考过程增量。
    ThinkingDelta { text: String },
    /// 工具调用开始（原文参数，防异常 64KB 护栏）。
    ToolStarted {
        call_id: String,
        name: String,
        input_summary: String,
    },
    /// 工具调用结束（原文输出，防异常 64KB 护栏）。
    ToolFinished {
        call_id: String,
        ok: bool,
        output_summary: String,
    },
    /// 请求确认工具执行。
    ApprovalRequested {
        approval_id: String,
        tool_name: String,
        summary: String,
        detail: Option<String>,
    },
    /// Agent 发起结构化或自由输入提问。
    QuestionRequested {
        question_id: String,
        prompt: String,
        options: Vec<QuestionOption>,
    },
    /// 上下文 token 用量更新（上限统一走 `SessionDriver::context_limit`）。
    ContextUpdated { used: u64 },
    /// 当前轮次结束。
    TurnFinished {
        ok: bool,
        interrupted: bool,
        error: Option<String>,
        usage: Option<TurnUsage>,
    },
}

/// 单个活跃驱动会话的控制句柄。
#[async_trait]
pub trait DriverSession: Send + Sync {
    /// 发送一轮用户输入并开始流式执行。
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError>;
    /// 回复待决的工具审批请求。
    async fn respond_approval(
        &self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), ProviderError>;
    /// 回复待决的 Agent 提问。
    async fn respond_question(
        &self,
        _question_id: &str,
        _answer: &str,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::Unsupported("当前驱动不支持交互式提问回调".into()))
    }
    /// 打断当前正在执行的轮次（优先原生协议打断，保留常驻热进程）。
    async fn interrupt(&self) -> Result<(), ProviderError>;
    /// 切换下一轮使用的模型族、推理强度与快速档。
    async fn set_model(
        &self,
        model: &str,
        effort: Option<&str>,
        fast: bool,
    ) -> Result<(), ProviderError>;
    /// 切换下一轮生效的权限档位。
    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError>;
    /// 触发上下文压缩（`/compact`）。
    async fn compact(&self) -> Result<(), ProviderError>;
    /// 关闭并清理底层常驻子进程资源。
    async fn stop(&self) -> Result<(), ProviderError>;
}

/// 核心接口 1：会话驱动抽象（每个 Agent 厂商只需实现此接口即可接入对话闭环）。
#[async_trait]
pub trait SessionDriver: Send + Sync {
    /// 厂商标识。
    fn kind(&self) -> ProviderKind;
    /// 探测 Hub 本机 CLI 可用状态、版本号与可选模型族列表。
    async fn probe(&self) -> ProviderInfo;
    /// 打开或恢复一个会话，返回控制句柄与标准事件流接收端。
    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError>;
    /// 指定模型族的上下文上限 token 数；0 表示尚未接入（各厂商统一设计待定）。
    fn context_limit(&self, _model: &str) -> u64 {
        0
    }
    /// 返回该厂商支持的通用斜杠命令列表。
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

/// 账号额度快照（第 3 / 5 期多桶额度接口底座）。
#[derive(Debug, Clone)]
pub struct QuotaSnapshot {
    pub plan_label: Option<String>,
    pub remaining_percent: Option<u8>,
    pub resets_at: Option<i64>,
}

/// 核心接口 2：账号环境隔离与额度查询（第 3 期按厂商实现）。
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

/// 核心接口 3：CLI 探测、主动安装、升级与卸载（后续按需实现）。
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
    /// 禁止国内直连，检测失败直接阻止启动。
    ProxyOnly,
    /// 要求代理但失败时仅告警（按账号可选）。
    ProxyWarnOnly,
}

/// 解析后的本机安全代理出口（真实代理凭证停留在内存中，不泄露给子进程）。
#[derive(Debug, Clone)]
pub struct ResolvedProxy {
    pub local_http_url: Option<String>,
    pub exit_country: Option<String>,
    pub latency_ms: Option<u32>,
}

/// 核心接口 4：代理桥与防国内直连校验（第 3 期落地）。
#[async_trait]
pub trait EgressResolver: Send + Sync {
    async fn resolve(
        &self,
        proxy_url: Option<&str>,
        policy: EgressPolicy,
    ) -> Result<ResolvedProxy, ProviderError>;
}
