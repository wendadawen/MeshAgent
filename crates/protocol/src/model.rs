//! 核心领域模型定义（全链路前后端共享）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

fn default_true() -> bool {
    true
}

/// 支持的 Agent 厂商标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// Cursor CLI（`agent acp`）。
    Cursor,
    /// 确定性模拟驱动（用于真实进程自动化测试）。
    Mock,
    /// Codex CLI（`codex app-server --stdio`）。
    Codex,
    /// Claude Code CLI（双向 `stream-json` + SDK 控制协议）。
    Claude,
    /// Antigravity CLI（`agy acp`）。
    Agy,
}

impl ProviderKind {
    /// 返回稳定的厂商短标识，用于日志与数据库存储。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cursor => "cursor",
            Self::Mock => "mock",
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Agy => "agy",
        }
    }
}

/// 会话工具执行权限档位。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// 默认全自动放行。
    #[default]
    Auto,
    /// 按需人工审批（CLI 拦下高危操作时同步推送给用户确认）。
    Ask,
}

/// 会话当前运行状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    /// 空闲，可立即接收新消息。
    #[default]
    Idle,
    /// 正在执行当前轮次。
    Running,
    /// 等待人工审批或回答提问。
    WaitingApproval,
    /// 最近一轮执行异常结束。
    Error,
}

/// 单个可选模型族信息（由驱动屏蔽底层参数拼接差异）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ModelInfo {
    /// 模型族基础 ID（如 `grok-4.7`、`gpt-5.6-sol`、`gemini-4-neon`、`sonnet`）。
    pub id: String,
    /// 面向界面展示的友好名称。
    pub label: String,
    /// 支持的推理强度列表（空表示无独立强度档）。
    #[serde(default)]
    pub efforts: Vec<String>,
    /// 默认推理强度。
    #[serde(default)]
    pub default_effort: Option<String>,
    /// 是否支持快速档。
    #[serde(default)]
    pub supports_fast: bool,
    /// 是否支持开关思考模式（同时提供普通版与 Thinking 版）。
    #[serde(default)]
    pub supports_thinking: bool,
    /// 支持思考模式时的默认状态。
    #[serde(default)]
    pub default_thinking: bool,
    /// 是否支持图片输入。
    #[serde(default = "default_true")]
    pub supports_image: bool,
    /// 支持的上下文窗口档位列表（如 `["200k", "1m"]` 或单档 `["256k"]`；空表示未声明）。
    #[serde(default)]
    pub context_tiers: Vec<String>,
    /// 默认上下文窗口档位。
    #[serde(default)]
    pub default_context_tier: Option<String>,
}

/// 厂商自动压缩支持规格（由驱动声明、服务端与前端共同以此为单一事实源）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum AutoCompactSpec {
    /// 支持自定义自动压缩阈值。
    Configurable {
        /// 是否支持 `"off"` 关闭自动压缩。
        supports_off: bool,
        /// 是否支持百分比格式（如 `"85%"`）。
        supports_percent: bool,
        /// 允许的最小 token 上限。
        #[ts(type = "number")]
        min_tokens: u64,
        /// 推荐快捷预设值列表（不含空串“默认”）。
        presets: Vec<String>,
    },
    /// 当前驱动协议暂不支持覆盖自动压缩阈值（如 `agy acp`）。
    FixedDefault { default_label: String },
    /// 由云端托管上下文（如 Cursor）。
    CloudManaged,
}

/// 厂商驱动运行态探测信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProviderInfo {
    pub kind: ProviderKind,
    pub label: String,
    /// 底层通信协议标识（如 `ACP` / `JSON-RPC` / `Stream` / `Mock`）。
    #[serde(default)]
    pub protocol: String,
    /// Hub 上是否检测到可用 CLI。
    pub available: bool,
    pub version: Option<String>,
    pub models: Vec<ModelInfo>,
    pub default_model: Option<String>,
    /// 该厂商的自动压缩能力规格。
    pub auto_compact: AutoCompactSpec,
    // 能力由驱动决定。未知不展示，运行时若 CLI 明确拒绝插话则改为排队。
    #[serde(default)]
    pub native_steer: bool,
    #[serde(default)]
    pub native_compact: bool,
}

/// 统一会话实体（普通会话与父/子会话共用同一数据结构）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub provider: ProviderKind,
    pub model: String,
    /// 当前推理强度档位（若模型支持）。
    #[serde(default)]
    pub effort: Option<String>,
    /// 是否开启快速档。
    #[serde(default)]
    pub fast: bool,
    /// 是否开启思考模式。
    #[serde(default)]
    pub thinking: bool,
    /// 当前上下文窗口档位（若模型支持，如 `"200k"` / `"1m"` / `"256k"`）。
    #[serde(default)]
    pub context_tier: Option<String>,
    // 此会话在各 Agent 中最近使用的模型配置和线程位置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub agent_profiles: Option<Vec<crate::AgentProfile>>,
    // 待注入的历史起点。0 表示自会话建立或最近一次清屏起。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number", optional)]
    pub handoff_after_seq: Option<u64>,
    /// 项目工作目录；为空表示无项目（侧栏归入「无项目」，后台使用独立沙箱目录）。
    #[serde(default)]
    pub cwd: Option<String>,
    pub permission: PermissionMode,
    pub status: SessionStatus,
    /// 对应底层 CLI 自带的持久化会话 ID（用于休眠唤醒与服务重启无感续聊）。
    pub external_id: Option<String>,
    /// 若为子会话，指向父会话 ID；顶层会话为空。
    pub parent_id: Option<String>,
    /// 子会话对应的隔离 Git worktree 分支名（如有）。
    #[serde(default)]
    pub worktree_branch: Option<String>,
    /// 创建 worktree 时主仓库所处的基准分支名（合并时核对防合错分支）。
    #[serde(default)]
    pub worktree_base_branch: Option<String>,
    /// 子会话来自父会话编组中的哪一行。
    #[serde(default)]
    pub roster_row_id: Option<String>,
    /// 本会话的子会话编组配置（子会话始终为空）。
    #[serde(default)]
    pub roster: SessionRoster,
    pub archived: bool,
    /// 会话最新完成回复是否尚未被任意已连接端阅读（在 Hub 持久化并实时同步）。
    #[serde(default)]
    pub unread: bool,
    /// 会话置顶时间戳（毫秒）；非空表示已置顶，并按此值倒序排列实现跨端同步置顶。
    #[serde(default)]
    #[ts(type = "number | null")]
    pub pinned_at: Option<i64>,
    /// 当前上下文已使用 token 数（若厂商上报）。
    #[ts(type = "number | null")]
    pub context_used: Option<u64>,
    /// 模型上下文上限 token 数；0 表示尚未接入。
    #[serde(default)]
    #[ts(type = "number")]
    pub context_limit: u64,
    /// 当前会话在 Hub 后台是否持有存活的常驻 CLI 子进程（纯运行态，不落盘）。
    #[serde(default)]
    pub process_alive: bool,
    #[ts(type = "number")]
    pub created_at: i64,
    #[ts(type = "number")]
    pub updated_at: i64,
}

/// 单个会话后台常驻 CLI 子进程的实时快照（PID、内存占用与活跃时间）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionProcessInfo {
    pub session_id: String,
    pub session_title: String,
    pub provider: ProviderKind,
    pub model: String,
    pub status: SessionStatus,
    /// 操作系统进程 ID（拉起中或测试驱动可能为空）。
    pub pid: Option<u32>,
    /// 进程树常驻内存（RSS，字节）；平台不支持或进程刚退出时为空。
    #[ts(type = "number | null")]
    pub memory_bytes: Option<u64>,
    /// 最近一次活跃的 Unix 毫秒时间戳。
    #[ts(type = "number")]
    pub last_active_at: i64,
    /// 子进程启动的 Unix 毫秒时间戳。
    #[ts(type = "number")]
    pub started_at: i64,
}

/// 图片附件（仅支持图片输入）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ImageAttachment {
    pub name: String,
    pub mime_type: String,
    /// Base64 编码的图片字节。
    pub data_base64: String,
}

/// 忙时排队等待发送的用户消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct QueuedMessage {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub images: Vec<ImageAttachment>,
    #[ts(type = "number")]
    pub queued_at: i64,
}

/// 审批或提问的决策者来源。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum DecisionActor {
    #[default]
    Human,
    ParentSession,
}

/// 工具审批决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Allow,
    Deny,
}

/// 待确认的工具审批请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ApprovalRequest {
    pub id: String,
    pub session_id: String,
    pub tool_name: String,
    pub summary: String,
    pub detail: Option<String>,
    /// 子会话请求先由父会话裁决期间为 `true`；上报给人或顶层会话为 `false`。
    #[serde(default)]
    pub awaiting_parent: bool,
    #[ts(type = "number")]
    pub created_at: i64,
    // 仅 Hub 发起的跨会话只读请求。必须由人在 Link 上明确选择来源，普通工具审批不能放行。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub history: Option<bool>,
}

/// Agent 提问的快捷选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
}

/// 单个结构化子问题（支持单选、多选或自由补充，供四家 CLI 统一呈现）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct QuestionItem {
    pub id: String,
    pub prompt: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
}

/// Agent 发起的待回答提问请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct QuestionRequest {
    pub id: String,
    pub session_id: String,
    pub prompt: String,
    pub options: Vec<QuestionOption>,
    /// 完整子问题列表（支持多题与多选；单题旧事件为空时前端回退使用 `prompt`/`options`）。
    #[serde(default)]
    pub items: Vec<QuestionItem>,
    /// 是否为回合结束后仍等待用户回复的异步提问（如 Codex `request_user_input_async`、Agy `ask_question`）；
    /// 为 `true` 时正常结束本轮后保留卡片不取消，回答时自动作为下一条纯文本消息发出。
    #[serde(default)]
    pub deferred: bool,
    /// 子会话提问先由父会话裁决期间为 `true`；上报给人或顶层会话为 `false`。
    #[serde(default)]
    pub awaiting_parent: bool,
    #[ts(type = "number")]
    pub created_at: i64,
}

/// 单轮推理 token 用量统计（用于回答页脚、会话详情与本地用量汇总）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct TurnUsage {
    #[serde(default)]
    #[ts(type = "number")]
    pub input_tokens: u64,
    #[serde(default)]
    #[ts(type = "number")]
    pub output_tokens: u64,
    #[serde(default)]
    #[ts(type = "number")]
    pub total_tokens: u64,
    /// 命中提示词缓存的输入 token 数（`input_tokens` 的子集，历史记录默认 0）。
    #[serde(default)]
    #[ts(type = "number")]
    pub cache_read_tokens: u64,
    /// 新写入提示词缓存的输入 token 数（主要为 Claude 上报，`input_tokens` 的子集，默认 0）。
    #[serde(default)]
    #[ts(type = "number")]
    pub cache_creation_tokens: u64,
    /// 本轮真实费用（微美元，1_000_000 = $1.00；厂商未上报时为空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number", optional)]
    pub cost_usd_micros: Option<u64>,
    // CLI 原生线程的累计估算费用。Hub 结算单轮费用时使用此计数器。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number", optional)]
    pub cost_counter_usd_micros: Option<u64>,
}

/// 会话上下文曲线上的回落/重置类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ContextResetKind {
    Compact,
    Clear,
    Switch,
}

/// 会话上下文长度变化采样点（由 Hub 从完整持久化事件流聚合）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ContextSample {
    #[ts(type = "number")]
    pub seq: u64,
    #[ts(type = "number")]
    pub ts: i64,
    #[ts(type = "number")]
    pub used: u64,
    #[ts(type = "number")]
    pub limit: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reset: Option<ContextResetKind>,
    // 边界标记可以没有对应的 token 水位。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub measured: Option<bool>,
}

/// 会话全量统计与上下文变化曲线（自建会话或最近一次 `/clear` 起的权威聚合，确保多端一致）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionStats {
    /// 已纳入本次统计的最新事件序号（前端增量叠加实时事件时的精确去重基线）。
    #[ts(type = "number")]
    pub as_of_seq: u64,
    pub turn_count: u32,
    pub total_usage: TurnUsage,
    pub has_usage: bool,
    pub context_history: Vec<ContextSample>,
    // 统计基于原始事件，与曲线展示采样无关。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number", optional)]
    pub context_peak: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub context_compactions: Option<u32>,
}

/// 目录选择与文件列表条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DirEntryInfo {
    pub name: String,
    pub path: String,
}

/// 已配对 Link 权限级别（仅保留读写与管理两级）。
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, TS,
)]
#[serde(rename_all = "snake_case")]
pub enum LinkLevel {
    /// 读写：正常会话与工作区控制，不可修改 Hub 系统设置。
    #[default]
    Write,
    /// 管理：可管理 Link 授权、Hub 服务与全部 Hub 设置。
    Admin,
}

/// 已配对 Link 元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LinkInfo {
    pub id: String,
    pub name: String,
    pub level: LinkLevel,
    #[ts(type = "number")]
    pub paired_at: i64,
    #[ts(type = "number")]
    pub last_seen_at: i64,
}

/// Hub 节点基础信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ServerInfo {
    pub node_id: String,
    pub name: String,
    pub version: String,
    pub platform: String,
    /// Hub 实际数据目录绝对路径（由 Hub 下发，前端不再硬编码 `~/.meshagent`）。
    #[serde(default)]
    pub data_dir: String,
    /// Hub 实际运行日志文件路径。
    #[serde(default)]
    pub log_path: String,
}

/// Hub 可调设置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct HubSettings {
    /// Hub 显示名称（侧栏、配对码与 Link 列表均使用）。
    pub name: String,
    /// 会话无活动多少分钟后释放常驻 CLI 进程；0 表示不休眠。
    pub idle_minutes: u32,
    /// 各厂商自定义启用的模型 ID 列表（未包含某个厂商键表示该厂商全部启用）。
    #[serde(default)]
    pub enabled_models: BTreeMap<ProviderKind, Vec<String>>,
    /// 远程 WSS 中继服务地址（未填表示仅局域网直连）。
    #[serde(default)]
    pub relay_url: Option<String>,
    /// 各厂商自定义自动压缩策略（未包含或空串表示走 CLI 默认；支持 `"off"` / `"85%"` / `"900K"` / 精确 token 数，按厂商能力校验）。
    #[serde(default)]
    pub auto_compact: BTreeMap<ProviderKind, String>,
}

/// 额度数据来源（无官方接口时如实标为本地统计，绝不编造百分比）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum QuotaSource {
    Official,
    LocalStats,
}

/// 本地用量统计窗口标识（结构化枚举，前端按此映射展示文案与汇总，绝不匹配中文 label）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum QuotaWindow {
    Hours5,
    Days7,
}

/// 单个厂商的一条额度统计桶（例如官方 5 小时 / 周窗口、账期额度或 Hub 本机近 5 小时 / 近 7 天统计）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct QuotaBucket {
    pub label: String,
    pub source: QuotaSource,
    /// 本地统计窗口枚举；官方额度桶为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub window: Option<QuotaWindow>,
    pub remaining_percent: Option<u8>,
    #[ts(type = "number | null")]
    pub resets_at: Option<i64>,
    /// 附加说明（如官方金额余额、已用/上限或停用状态）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub detail: Option<String>,
    #[ts(type = "number")]
    pub input_tokens: u64,
    #[ts(type = "number")]
    pub output_tokens: u64,
    #[serde(default)]
    #[ts(type = "number")]
    pub cache_read_tokens: u64,
    #[serde(default)]
    #[ts(type = "number")]
    pub cache_creation_tokens: u64,
    /// 该时间窗口内是否存在任意一轮上报了 token 用量（区分「未上报」与「真实为 0」）。
    #[serde(default)]
    pub has_token_usage: bool,
    pub turns: u32,
    /// 该时间窗口内厂商上报的累计费用（微美元，1_000_000 = $1.00；无上报时为 0）。
    #[serde(default)]
    #[ts(type = "number")]
    pub cost_usd_micros: u64,
}

/// 单个厂商的本机登录态、套餐与多桶额度快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProviderQuota {
    pub provider: ProviderKind,
    pub logged_in: bool,
    pub plan_label: Option<String>,
    pub buckets: Vec<QuotaBucket>,
}

/// 默认子会话无输出唤醒父会话时长（分钟）。
pub const DEFAULT_SILENT_WAKE_MINUTES: u32 = 5;

fn default_silent_wake_minutes() -> u32 {
    DEFAULT_SILENT_WAKE_MINUTES
}

/// 子会话编组中的单行并发模板（不含角色说明，并发上限 1–8）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RosterRow {
    pub id: String,
    pub provider: ProviderKind,
    pub model: String,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub fast: bool,
    #[serde(default)]
    pub thinking: bool,
    #[serde(default)]
    #[ts(optional)]
    pub context_tier: Option<String>,
    /// 可选权限覆盖；为空表示继承父会话权限模式。
    #[serde(default)]
    pub permission: Option<PermissionMode>,
    /// 该行允许同时运行的最大子会话并发数（1–8）。
    pub count: u8,
}

/// 会话级子会话编组配置（`rows` 为空表示不启用子会话调度）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionRoster {
    #[serde(default)]
    pub rows: Vec<RosterRow>,
    /// 子会话无输出多少分钟后唤醒父会话（0 表示关闭看门狗，默认 5 分钟）。
    #[serde(default = "default_silent_wake_minutes")]
    pub silent_wake_minutes: u32,
}

impl Default for SessionRoster {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            silent_wake_minutes: DEFAULT_SILENT_WAKE_MINUTES,
        }
    }
}

impl SessionRoster {
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// 用户挂载的外部 MCP 服务配置（所有会话通用，如浏览器控制等外围工具）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ExternalMcpServer {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}
