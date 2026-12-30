//! 核心领域模型定义（全链路前后端共享）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
#[cfg(test)]
use ts_rs::TS;

pub use crate::model_prefs::{ModelPref, ModelPrefs, ModelSelection};
pub use crate::usage::{MAX_TURN_INFERENCES, TurnInference, TurnUsage};

/// 反序列化须在 JS 安全整数范围内的 `u64`（缺失或 `null` 归零，超 `2^53 - 1` 拒绝）。
pub(crate) fn deserialize_safe_u64_or_null<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(crate::serde_util::deserialize_opt_safe_u64(deserializer)?.unwrap_or(0))
}

fn default_true() -> bool {
    true
}

/// 支持的 Agent 厂商标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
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
            Self::Mock => "mock",
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Agy => "agy",
        }
    }
}

/// 会话工具执行权限档位。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// 默认全自动放行。
    #[default]
    Auto,
    /// 按需人工审批（CLI 拦下高危操作时同步推送给用户确认）。
    Ask,
}

/// 会话当前运行状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct ModelInfo {
    /// 模型族基础 ID（如 `gpt-5`、`gemini-2.5-pro`、`sonnet`）。
    pub id: String,
    /// 面向界面展示的友好名称。
    pub label: String,
    /// 支持的推理强度列表（空表示无独立强度档）。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub efforts: Vec<String>,
    /// 默认推理强度。
    #[serde(default)]
    pub default_effort: Option<String>,
    /// 是否支持快速档。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub supports_fast: bool,
    /// 是否支持开关思考模式（同时提供普通版与 Thinking 版）。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub supports_thinking: bool,
    /// 支持思考模式时的默认状态。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub default_thinking: bool,
    /// 是否支持图片输入。
    #[serde(
        default = "default_true",
        deserialize_with = "crate::serde_util::null_as_true"
    )]
    pub supports_image: bool,
    /// 支持的上下文窗口档位列表（如 `["200k", "1m"]` 或单档 `["256k"]`；空表示未声明）。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub context_tiers: Vec<String>,
    /// 默认上下文窗口档位。
    #[serde(default)]
    pub default_context_tier: Option<String>,
}

/// 厂商自动压缩支持规格（由驱动声明、服务端与前端共同以此为单一事实源）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum AutoCompactSpec {
    /// 支持自定义自动压缩阈值。
    Configurable {
        /// 是否支持 `"off"` 关闭自动压缩。
        supports_off: bool,
        /// 是否支持百分比格式（如 `"85%"`）。
        supports_percent: bool,
        /// 推荐快捷预设值列表（不含空串“默认”）。
        presets: Vec<String>,
    },
    /// 当前驱动协议暂不支持覆盖自动压缩阈值（如 `agy acp`）。
    FixedDefault { default_label: String },
}

/// 厂商驱动运行态探测信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct ProviderInfo {
    pub kind: ProviderKind,
    pub label: String,
    /// 底层通信协议标识（如 `ACP` / `JSON-RPC` / `Stream` / `Mock`）。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub protocol: String,
    /// Hub 上是否检测到可用 CLI。
    pub available: bool,
    pub version: Option<String>,
    pub models: Vec<ModelInfo>,
    pub default_model: Option<String>,
    /// 该厂商的自动压缩能力规格。
    pub auto_compact: AutoCompactSpec,
    // 能力由驱动决定。未知不展示，运行时若 CLI 明确拒绝插话则改为排队。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub native_steer: bool,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub native_compact: bool,
    /// 当前快照是否来自瞬态失败或冷启磁盘保底的旧缓存（`true` 时界面克制提示「上次同步」）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub stale: Option<bool>,
    /// 上次成功探测的 Unix 毫秒时间戳。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub checked_at: Option<i64>,
}

/// 统一会话实体（普通会话与父/子会话共用同一数据结构）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct Session {
    pub id: String,
    pub title: String,
    pub provider: ProviderKind,
    pub model: String,
    /// 当前推理强度档位（若模型支持）。
    #[serde(default)]
    pub effort: Option<String>,
    /// 是否开启快速档。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub fast: bool,
    /// 是否开启思考模式。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub thinking: bool,
    /// 当前上下文窗口档位（若模型支持，如 `"200k"` / `"1m"` / `"256k"`）。
    #[serde(default)]
    pub context_tier: Option<String>,
    /// 此会话在各 Agent 中最近使用的模型配置（仅含展示/切回所需的模型参数，不含后端检查点）。
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "crate::serde_util::null_as_default"
    )]
    #[cfg_attr(test, ts(as = "Option<BTreeMap<ProviderKind, ModelPref>>", optional))]
    pub agent_models: BTreeMap<ProviderKind, ModelPref>,
    /// 项目工作目录；为空表示无项目（侧栏归入「无项目」，后台使用独立沙箱目录）。
    #[serde(default)]
    pub cwd: Option<String>,
    pub permission: PermissionMode,
    pub status: SessionStatus,
    /// 对应底层 CLI 自带的持久化会话 ID（用于休眠唤醒与服务重启无感续聊）。
    pub external_id: Option<String>,
    /// 若为子会话，指向父会话 ID；顶层会话为空。
    pub parent_id: Option<String>,
    pub archived: bool,
    /// 会话最新完成回复是否尚未被任意已连接端阅读（在 Hub 持久化并实时同步）。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub unread: bool,
    /// 会话置顶时间戳（毫秒）；非空表示已置顶，并按此值倒序排列实现跨端同步置顶。
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub pinned_at: Option<i64>,
    /// 当前上下文已使用 token 数（若厂商上报）。
    #[serde(deserialize_with = "crate::serde_util::deserialize_opt_safe_u64")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub context_used: Option<u64>,
    /// 模型上下文上限 token 数；0 表示尚未接入。
    #[serde(default, deserialize_with = "deserialize_safe_u64_or_null")]
    #[cfg_attr(test, ts(type = "number"))]
    pub context_limit: u64,
    /// 权威推算的自动压缩触发水位 token 数（仅已知且小于 `context_limit` 时非空，纯运行态不落盘）。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::serde_util::deserialize_opt_safe_u64"
    )]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub auto_compact_threshold: Option<u64>,
    /// 当前会话在 Hub 后台是否持有存活的常驻 CLI 子进程（纯运行态，不落盘）。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub process_alive: bool,
    /// 当前会话待处理审批或提问的一句话摘要（纯运行态，供侧栏与收件箱快速辨识，不落盘）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub pending_summary: Option<String>,
    #[cfg_attr(test, ts(type = "number"))]
    pub created_at: i64,
    #[cfg_attr(test, ts(type = "number"))]
    pub updated_at: i64,
}

/// 跨会话全文搜索命中条目（由 Hub SQLite FTS5 索引实时返回）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct SessionSearchHit {
    pub session_id: String,
    pub title: String,
    pub cwd: Option<String>,
    pub archived: bool,
    pub snippet: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub updated_at: i64,
}

/// 单个会话后台常驻 CLI 子进程的实时快照（PID、内存占用与活跃时间）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct SessionProcessInfo {
    pub session_id: String,
    pub session_title: String,
    pub provider: ProviderKind,
    pub model: String,
    pub status: SessionStatus,
    /// 操作系统进程 ID（拉起中或测试驱动可能为空）。
    pub pid: Option<u32>,
    /// 进程树常驻内存（RSS，字节）；平台不支持或进程刚退出时为空。
    #[serde(deserialize_with = "crate::serde_util::deserialize_opt_safe_u64")]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub memory_bytes: Option<u64>,
    /// 最近一次活跃的 Unix 毫秒时间戳。
    #[cfg_attr(test, ts(type = "number"))]
    pub last_active_at: i64,
    /// 子进程启动的 Unix 毫秒时间戳。
    #[cfg_attr(test, ts(type = "number"))]
    pub started_at: i64,
}

/// 图片附件（仅支持图片输入）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct ImageAttachment {
    pub name: String,
    pub mime_type: String,
    /// Base64 编码的图片字节。
    pub data_base64: String,
}

/// 忙时排队等待发送的用户消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct QueuedMessage {
    pub id: String,
    pub text: String,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub images: Vec<ImageAttachment>,
    #[cfg_attr(test, ts(type = "number"))]
    pub queued_at: i64,
}

/// 审批或提问的决策者来源。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(rename_all = "snake_case")]
pub enum DecisionActor {
    #[default]
    Human,
    ParentSession,
}

/// 工具审批决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Allow,
    Deny,
}

/// 待确认的工具审批请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct ApprovalRequest {
    pub id: String,
    pub session_id: String,
    pub tool_name: String,
    pub summary: String,
    pub detail: Option<String>,
    #[cfg_attr(test, ts(type = "number"))]
    pub created_at: i64,
}

/// Agent 提问的快捷选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
}

/// 单个结构化子问题（支持单选、多选或自由补充，供各家 CLI 统一呈现）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct QuestionItem {
    pub id: String,
    pub prompt: String,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub options: Vec<QuestionOption>,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub multi_select: bool,
}

/// Agent 发起的待回答提问请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct QuestionRequest {
    pub id: String,
    pub session_id: String,
    /// 完整子问题列表（统一表示单题与多题提问）。
    pub items: Vec<QuestionItem>,
    /// 是否为回合结束后仍等待用户回复的异步提问（如 Codex `request_user_input_async`、Agy `ask_question`）；
    /// 为 `true` 时正常结束本轮后保留卡片不取消，回答时自动作为下一条纯文本消息发出。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub deferred: bool,
    /// 子会话提问先由父会话裁决期间为 `true`；上报给人或顶层会话为 `false`。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub awaiting_parent: bool,
    #[cfg_attr(test, ts(type = "number"))]
    pub created_at: i64,
}

impl QuestionRequest {
    /// 汇总子问题文案（供交接记录、通知与父会话代答展示）。
    pub fn summary(&self) -> String {
        self.items
            .iter()
            .map(|item| item.prompt.trim())
            .filter(|prompt| !prompt.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// 会话上下文曲线上的回落/重置类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(rename_all = "snake_case")]
pub enum ContextResetKind {
    Compact,
    Switch,
}

/// 会话上下文长度变化采样点（由 Hub 从完整持久化事件流聚合）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct ContextSample {
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub seq: u64,
    #[cfg_attr(test, ts(type = "number"))]
    pub ts: i64,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub used: u64,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub limit: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reset: Option<ContextResetKind>,
    // 边界标记可以没有对应的 token 水位。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub measured: Option<bool>,
}

/// 会话全量统计与上下文变化曲线（自建会话起的权威聚合，确保多端一致）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct SessionStats {
    /// 已纳入本次统计的最新事件序号（前端增量叠加实时事件时的精确去重基线）。
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub as_of_seq: u64,
    pub turn_count: u32,
    pub total_usage: TurnUsage,
    pub has_usage: bool,
    pub context_history: Vec<ContextSample>,
    // 统计基于原始事件，与曲线展示采样无关。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::serde_util::deserialize_opt_safe_u64"
    )]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub context_peak: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub context_compactions: Option<u32>,
}

/// 目录选择与文件列表条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct DirEntryInfo {
    pub name: String,
    pub path: String,
}

/// 已配对 Link 元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct LinkInfo {
    pub id: String,
    pub name: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub last_seen_at: i64,
}

/// Hub 节点基础信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct ServerInfo {
    pub node_id: String,
    pub name: String,
    pub version: String,
    pub platform: String,
    /// Hub 实际数据目录绝对路径（由 Hub 下发，前端不推断目录）。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub data_dir: String,
    /// Hub 实际运行日志文件路径。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub log_path: String,
}

/// Hub 可调设置。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct HubSettings {
    /// Hub 显示名称（侧栏、配对码与 Link 列表均使用）。
    pub name: String,
    /// 会话无活动多少分钟后释放常驻 CLI 进程；0 表示不休眠。
    pub idle_minutes: u32,
    /// 全局允许主 Agent 调度的模型清单（默认空表示全部拒绝）。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub delegated_models: BTreeMap<ProviderKind, Vec<String>>,
    /// 单会话同时运行（含等待审批）的子代理上限（默认 32，范围 1..=256）。
    #[serde(
        default = "crate::serde_util::default_max_running_children",
        deserialize_with = "crate::serde_util::null_as_default_max_running_children"
    )]
    pub max_running_children: u32,
    /// 远程 WSS 中继服务地址（未填表示仅局域网直连）。
    #[serde(default)]
    pub relay_url: Option<String>,
    /// 各厂商自定义自动压缩策略（未包含或空串表示走 CLI 默认；支持 `"off"` / `"85%"` / `"900K"` / 精确 token 数，按厂商能力校验）。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub auto_compact: BTreeMap<ProviderKind, String>,
    /// 是否默认向会话挂载内置隔离浏览器 MCP（按根会话隔离标签页，默认开启）。
    #[serde(
        default = "default_true",
        deserialize_with = "crate::serde_util::null_as_true"
    )]
    pub browser_mcp_enabled: bool,
    /// 按 Agent 记住的用户最近显式提交模型偏好（跨端同步，不含权限、目录、密钥或草稿）。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub model_prefs: ModelPrefs,
}

/// 厂商官方额度桶：百分比、重置时间及余额说明均由厂商提供。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct QuotaBucket {
    /// 稳定桶标识（如 `five_hour`、`seven_day`、`gemini_5h`），供界面结构化识别与去重。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub id: Option<String>,
    /// 归属作用域（`global` 或模型池标识如 `gemini`、`claude_gpt`、`sonnet`、`opus`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub scope: Option<String>,
    /// 额度窗口总时长（分钟），用于计算消耗节奏。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::serde_util::deserialize_opt_safe_u64"
    )]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub window_duration_mins: Option<u64>,
    pub label: String,
    #[serde(deserialize_with = "crate::serde_util::deserialize_optional_percent")]
    pub remaining_percent: Option<u8>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub resets_at: Option<i64>,
    // 附加说明（如官方金额余额、已用/上限或停用状态）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub detail: Option<String>,
}

/// 单个厂商的本机登录态、套餐与多桶额度快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct ProviderQuota {
    pub provider: ProviderKind,
    pub logged_in: bool,
    pub plan_label: Option<String>,
    pub buckets: Vec<QuotaBucket>,
    /// 上次成功探测的 Unix 毫秒时间戳。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub checked_at: Option<i64>,
    /// 当前快照是否来自瞬态失败或冷启磁盘保底的旧缓存（`true` 时界面克制提示「上次同步」）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub stale: Option<bool>,
}

/// 用户挂载的外部 MCP 服务配置（所有会话通用，如浏览器控制等外围工具）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct ExternalMcpServer {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Hub 数据目录各分类磁盘占用统计（单位：字节）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct HubStorageStats {
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub db_bytes: u64,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub browser_cache_bytes: u64,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub browser_output_bytes: u64,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub logs_bytes: u64,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub other_bytes: u64,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub total_bytes: u64,
}

/// Hub 存储一键瘦身结果（返回释放字节数、清理僵尸会话行数与最新占用快照）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct HubStorageCleanupResult {
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub reclaimed_bytes: u64,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub purged_zombie_sessions: u64,
    pub storage: HubStorageStats,
}
