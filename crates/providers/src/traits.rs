//! 厂商驱动层核心抽象接口。
//!
//! 定义 `SessionDriver`（会话执行、标准化事件流与本机官方额度探测）与 `DriverSession` 会话控制句柄。

use std::path::PathBuf;

use async_trait::async_trait;
use mesh_protocol::{
    ApprovalDecision, ClaudeCacheTtlConfig, ErrorPayload, ExternalMcpServer, ImageAttachment,
    PermissionMode, ProviderInfo, ProviderKind, QuestionItem, QuotaBucket, StreamChannel,
    TurnUsage,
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
}

/// 单轮用户输入（正文 + 可选图片附件）。
#[derive(Debug, Clone, Default)]
pub struct TurnInput {
    /// 需要原生投递回执时携带 Hub 轮次；插话携带发送键，没被模型看到时凭它退回。
    pub delivery_id: Option<String>,
    pub text: String,
    pub images: Vec<ImageAttachment>,
}

/// 上报带发送键的插话是否还在等模型看到。
pub(crate) fn report_steer(
    events: &mpsc::UnboundedSender<DriverEvent>,
    delivery_id: Option<&String>,
    waiting: bool,
) {
    if let Some(id) = delivery_id {
        let _ = events.send(DriverEvent::SteerWaiting {
            id: id.clone(),
            waiting,
        });
    }
}

impl TurnInput {
    pub(crate) fn accepted(&self, events: &mpsc::UnboundedSender<DriverEvent>) {
        if let Some(turn_id) = &self.delivery_id {
            let _ = events.send(DriverEvent::InputAccepted {
                turn_id: turn_id.clone(),
            });
        }
    }
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            delivery_id: None,
            text: text.into(),
            images: Vec::new(),
        }
    }
}

/// 启动或恢复底层 CLI 会话所需的完整上下文。
#[derive(Debug, Clone)]
pub struct SessionLaunchSpec {
    /// 实际运行工作目录。
    pub cwd: PathBuf,
    /// 使用的模型族 ID。
    pub model: String,
    /// 推理强度档位（若模型支持）。
    pub effort: Option<String>,
    /// 是否开启快速档。
    pub fast: bool,
    /// 是否开启思考模式。
    pub thinking: bool,
    /// 上下文窗口档位（若模型支持，如 `"200k"` / `"1m"` / `"256k"`）。
    pub context_tier: Option<String>,
    /// 工具执行权限档位。
    pub permission: PermissionMode,
    /// 若恢复既有会话，携带底层 CLI 的会话 ID。
    pub external_id: Option<String>,
    /// 透传给该会话的外部 MCP 服务清单。
    pub mcp_servers: Vec<ExternalMcpServer>,
    /// Hub 为该厂商配置的自动压缩策略（空表示遵循 CLI 默认行为，由各驱动自行翻译为原生参数或环境变量）。
    pub auto_compact: Option<String>,
    /// Claude Code 进程级 Prompt Cache TTL 覆盖（主会话与子代理；`None` 表示遵循 CLI 默认）。
    pub claude_cache_ttl: Option<ClaudeCacheTtlConfig>,
    /// Hub 注入的 MeshAgent 工作台系统约定（精简英文指令；空表示不注入）。
    pub system_prompt: Option<String>,
}

/// 底层常驻 CLI 子进程的实时存活状态与 PID。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverProcessStatus {
    pub alive: bool,
    pub pid: Option<u32>,
}

/// 驱动向会话中心推送的标准化底层事件。
#[derive(Debug, Clone)]
pub enum DriverEvent {
    /// 已取得原生轮号或完成用户帧写入。
    InputAccepted { turn_id: String },
    /// 底层 CLI 子进程拉起或退出时的存活态变化通知。
    ProcessStateChanged { alive: bool },
    /// 底层 CLI 分配或确认的持久化会话 ID（落盘后供休眠与重启自动续聊）。
    ExternalId { external_id: String },
    /// 底层续聊（如 `session/load` / `thread/resume`）失败并已回退新建空白会话，需会话层重建交接上下文。
    SessionReset { reason: String },
    /// 助手正文增量。
    TextDelta { text: String },
    /// 思考过程增量。
    ThinkingDelta { text: String },
    /// 底层流式断流重试，撤回对应通道末尾尚未落定的指定字符数草稿（按 Unicode 标量值计数）。
    StreamRollback {
        channel: StreamChannel,
        chars: usize,
    },
    /// 工具调用开始（原文参数，防异常 64KB 护栏）。
    ToolStarted {
        call_id: String,
        name: String,
        input_summary: String,
    },
    /// 工具调用结束（原文输出，防异常 64KB 护栏；若启动时缺入参摘要可在此回填）。
    ToolFinished {
        call_id: String,
        ok: bool,
        output_summary: String,
        input_summary: Option<String>,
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
        items: Vec<QuestionItem>,
        /// 是否为回合结束后通过下一条纯文本回复回答的异步提问。
        deferred: bool,
    },
    /// 上下文 token 用量更新（`limit` 为驱动动态上报的窗口上限，未上报时保持已有值）。
    ContextUpdated { used: u64, limit: Option<u64> },
    /// 只报告窗口规格，驱动没有测得本次上下文占用。
    ContextWindow { limit: u64 },
    /// 底层确认完成一次上下文压缩。
    ContextCompacted,
    /// CLI 没等输入就自己开跑了一段（如它自带的后台任务完成），以 `TurnFinished` 结束。
    SelfTurnStarted,
    /// `send_turn` 的输入并进了正在跑的自启段，两者共用一个 `TurnFinished`。
    SelfTurnJoined,
    /// 已接收的插话（`delivery_id`）是否还在等模型看到；不报告的驱动视为接收即看到。
    SteerWaiting { id: String, waiting: bool },
    /// 当前轮次结束。
    TurnFinished {
        ok: bool,
        interrupted: bool,
        /// 失败原因（CLI 原话放进 detail）；被打断时为空，缺省由会话层补成 `TurnFailed`。
        error: Option<ErrorPayload>,
        usage: Option<TurnUsage>,
    },
}

/// 单个活跃驱动会话的控制句柄。
#[async_trait]
pub trait DriverSession: Send + Sync {
    /// 启动发送任务。返回成功只代表占位，实际投递由 InputAccepted 确认。
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError>;
    /// 向当前原生轮次追加输入，不结束该轮。仅 Unsupported 允许回退排队，超时或归属不明禁止重发。
    async fn steer(&self, _input: &TurnInput) -> Result<(), ProviderError> {
        Err(ProviderError::Unsupported("此驱动没有原生插话能力".into()))
    }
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
        _answer: &[mesh_protocol::QuestionAnswer],
    ) -> Result<(), ProviderError> {
        Err(ProviderError::Unsupported(
            "当前驱动不支持交互式提问回调".into(),
        ))
    }
    /// 打断当前正在执行的轮次（优先原生协议打断，保留常驻热进程）。
    async fn interrupt(&self) -> Result<(), ProviderError>;
    /// 切换下一轮使用的模型族、推理强度、快速档、思考模式与上下文窗口档位。
    async fn set_model(
        &self,
        model: &str,
        effort: Option<&str>,
        fast: bool,
        thinking: bool,
        context_tier: Option<&str>,
    ) -> Result<(), ProviderError>;
    /// 切换下一轮生效的权限档位。
    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError>;
    /// 触发上下文压缩（`/compact`）。
    async fn compact(&self) -> Result<(), ProviderError>;
    /// 查询底层常驻 CLI 子进程是否存活及其 OS PID。
    async fn process_status(&self) -> DriverProcessStatus {
        DriverProcessStatus {
            alive: false,
            pid: None,
        }
    }
    /// CLI 自带的后台任务是否还在跑；此时休眠进程会连任务一起杀掉。
    async fn has_background_tasks(&self) -> bool {
        false
    }
    /// 当前连接可否直接接收下一轮，不需要重新握手或替换进程。
    async fn ready_for_turn(&self) -> bool {
        self.process_status().await.alive
    }
    /// 主动预热并建立底层常驻 CLI 子进程连接（已在运行则直接返回）。
    async fn warm_up(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    /// 关闭并清理底层常驻子进程资源。
    async fn stop(&self) -> Result<(), ProviderError>;
}

/// 单厂商官方登录态、套餐与实时剩余额度快照（仅含上游权威视角，不含 Hub 本地统计）。
#[derive(Debug, Clone, Default)]
pub struct ProviderQuotaSnapshot {
    pub logged_in: bool,
    pub plan_label: Option<String>,
    pub buckets: Vec<QuotaBucket>,
    /// 上次成功探测的 Unix 毫秒时间戳。
    pub checked_at: Option<i64>,
    /// 当前快照是否来自瞬态失败或冷启磁盘保底的旧缓存。
    pub stale: Option<bool>,
    /// 本次探测是否遭遇超时/瞬态失败（注册表据此保旧标 `stale`，不向协议透传）。
    pub transient_failure: bool,
    /// 本次探测是否明确确认未登录或未安装 CLI（注册表据此清除旧缓存，不向协议透传）。
    pub confirmed_logged_out: bool,
}

/// 会话驱动抽象，每个 Agent 厂商实现此接口接入对话流程。
#[async_trait]
pub trait SessionDriver: Send + Sync {
    /// 厂商标识。
    fn kind(&self) -> ProviderKind;
    /// 返回厂商的展示标签与协议名称（单一真源，供超时占位与探测降级复用）。
    fn display_meta(&self) -> (&'static str, &'static str) {
        (self.kind().as_str(), "")
    }
    /// 强制刷新前清空驱动私有冷却/节流缓存（如 `agy`），默认无操作。
    async fn invalidate_probe_caches(&self) {}
    /// 仅清空额度探测缓存而不作废模型探测缓存或失败冷却，默认无操作。
    async fn invalidate_quota_caches(&self) {}
    /// 探测 Hub 本机 CLI 可用状态、版本号与可选模型族列表。
    async fn probe(&self) -> ProviderInfo;
    /// 本进程内的账号代次。不同代次的额度不能互相回填。
    fn quota_generation(&self) -> u64 {
        0
    }
    /// 探测本机该厂商的登录态、套餐与官方剩余额度（各厂商独立封装在各自的 `quota.rs` 中，失败时安全降级）。
    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        ProviderQuotaSnapshot::default()
    }
    /// 打开或恢复一个会话，返回控制句柄与标准事件流接收端。
    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError>;
}
