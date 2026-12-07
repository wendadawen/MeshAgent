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
#[ts(export)]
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
#[ts(export)]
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
#[ts(export)]
pub enum SessionStatus {
    /// 空闲，可立即接收新消息。
    #[default]
    Idle,
    /// 排队等待可用槽位（子会话编组满员时使用）。
    Queued,
    /// 正在执行当前轮次。
    Running,
    /// 等待人工审批或回答提问。
    WaitingApproval,
    /// 最近一轮执行异常结束。
    Error,
    /// 已归档折叠。
    Archived,
}

/// 单个可选模型族信息（由驱动屏蔽底层参数拼接差异）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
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
}

/// 厂商驱动运行态探测信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ProviderInfo {
    pub kind: ProviderKind,
    pub label: String,
    /// Hub 上是否检测到可用 CLI。
    pub available: bool,
    pub version: Option<String>,
    pub models: Vec<ModelInfo>,
    pub default_model: Option<String>,
}

/// 统一会话实体（普通会话与父/子会话共用同一数据结构）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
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
    /// 项目工作目录；为空表示无项目（侧栏归入「无项目」，后台使用独立沙箱目录）。
    #[serde(default)]
    pub cwd: Option<String>,
    pub permission: PermissionMode,
    pub status: SessionStatus,
    /// 绑定的账号 ID（空表示使用本机默认登录态）。
    #[serde(default)]
    pub account_id: Option<String>,
    /// 对应底层 CLI 自带的持久化会话 ID（用于休眠唤醒与服务重启无感续聊）。
    pub external_id: Option<String>,
    /// 若为子会话，指向父会话 ID；顶层会话为空。
    pub parent_id: Option<String>,
    /// 子会话对应的隔离 Git worktree 分支名（如有）。
    #[serde(default)]
    pub worktree_branch: Option<String>,
    /// 子会话来自父会话编组中的哪一行（预留给第 4 期）。
    #[serde(default)]
    pub roster_row_id: Option<String>,
    pub archived: bool,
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
#[ts(export)]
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
#[ts(export)]
pub struct ImageAttachment {
    pub name: String,
    pub mime_type: String,
    /// Base64 编码的图片字节。
    pub data_base64: String,
}

/// 忙时排队等待发送的用户消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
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
#[ts(export)]
pub enum DecisionActor {
    #[default]
    Human,
    ParentSession,
}

/// 工具审批决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ApprovalDecision {
    Allow,
    Deny,
}

/// 待确认的工具审批请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ApprovalRequest {
    pub id: String,
    pub session_id: String,
    pub tool_name: String,
    pub summary: String,
    pub detail: Option<String>,
    #[ts(type = "number")]
    pub created_at: i64,
}

/// Agent 提问的快捷选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
}

/// Agent 发起的待回答提问请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct QuestionRequest {
    pub id: String,
    pub session_id: String,
    pub prompt: String,
    pub options: Vec<QuestionOption>,
    #[ts(type = "number")]
    pub created_at: i64,
}

/// 单轮推理 token 用量统计（用于回答页脚、会话详情与本地用量汇总）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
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
}

/// 会话上下文曲线上的回落/重置类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ContextResetKind {
    Compact,
    Clear,
    Switch,
}

/// 会话上下文长度变化采样点（由 Hub 从完整持久化事件流聚合）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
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
}

/// 会话全量统计与上下文变化曲线（自建会话或最近一次 `/clear` 起的权威聚合，确保多端一致）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SessionStats {
    /// 已纳入本次统计的最新事件序号（前端增量叠加实时事件时的精确去重基线）。
    #[ts(type = "number")]
    pub as_of_seq: u64,
    pub turn_count: u32,
    pub total_usage: TurnUsage,
    pub has_usage: bool,
    pub context_history: Vec<ContextSample>,
}

/// 目录选择与文件列表条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct DirEntryInfo {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
}

/// 已配对 Link 权限级别（仅保留读写与管理两级）。
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, TS,
)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum LinkLevel {
    /// 读写：正常会话与工作区控制，不可修改 Hub 系统设置。
    #[default]
    Write,
    /// 管理：可管理 Link 授权、Hub 服务与全部 Hub 设置。
    Admin,
}

/// 已配对 Link 元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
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
#[ts(export)]
pub struct ServerInfo {
    pub node_id: String,
    pub name: String,
    pub version: String,
    pub platform: String,
}

/// Hub 可调设置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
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
    /// Hub 维护的出口代理池（供各账号按需绑定）。
    #[serde(default)]
    pub proxies: Vec<ProxyEntry>,
    /// 各厂商自定义自动压缩策略（未包含或空串表示走 CLI 默认；支持 `"off"` / `"85%"` / `"900K"` / 精确 token 数，按厂商能力校验）。
    #[serde(default)]
    pub auto_compact: BTreeMap<ProviderKind, String>,
}

/// 代理池中的单条出口代理配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ProxyEntry {
    pub id: String,
    pub name: String,
    /// 代理协议（`"socks5"` 或 `"http"`）。
    pub scheme: String,
    /// 代理主机与端口（如 `127.0.0.1:7890`）。
    pub endpoint: String,
}

/// 厂商账号与运行环境配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct AccountProfile {
    pub id: String,
    pub provider: ProviderKind,
    pub label: String,
    /// 隔离账号配置目录（空表示本机默认登录态）。
    pub home_dir: Option<String>,
    /// API 中转地址（密钥不进协议与响应）。
    pub api_base_url: Option<String>,
    /// 是否已在 Hub 私有密钥库保存该账号的 API 密钥（仅只读标记，不暴露明文）。
    #[serde(default)]
    pub has_api_key: bool,
    /// 账号级独立代理地址（如 `socks5://127.0.0.1:7890` 或 `http://...`）。
    pub proxy_url: Option<String>,
    /// 按账号开启防国内直连保护（启动前验非 CN 出口 + 运行期 fail-closed）。
    #[serde(default)]
    pub block_cn_direct: bool,
}

/// 额度数据来源（无官方接口时如实标为本地统计，绝不编造百分比）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum QuotaSource {
    Official,
    LocalStats,
}

/// 单个账号的一条额度统计桶（例如近 5 小时、近 7 天或官方窗口）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct QuotaBucket {
    pub label: String,
    pub source: QuotaSource,
    pub remaining_percent: Option<u8>,
    #[ts(type = "number | null")]
    pub resets_at: Option<i64>,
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
}

/// 单个账号的登录态与多桶额度快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct AccountQuota {
    /// `None` 表示该厂商的本机默认登录态。
    pub account_id: Option<String>,
    pub provider: ProviderKind,
    pub label: String,
    pub logged_in: bool,
    pub plan_label: Option<String>,
    pub buckets: Vec<QuotaBucket>,
}

/// 用户挂载的外部 MCP 服务配置（所有会话通用，如浏览器控制等外围工具）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ExternalMcpServer {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}
