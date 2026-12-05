//! 核心领域模型定义（全链路前后端共享）。

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// 支持的 Agent 厂商标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ProviderKind {
    /// Cursor CLI（第 1 阶段主验证驱动）。
    Cursor,
    /// 确定性模拟驱动（用于真实进程自动化测试）。
    Mock,
    /// Codex CLI（第 3 阶段）。
    Codex,
    /// Claude Code CLI（第 3 阶段）。
    Claude,
    /// Antigravity CLI（第 3 阶段）。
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
    /// 默认全自动放行（信任项目或隔离 worktree 场景）。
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
    /// 正在执行当前轮次。
    Running,
    /// 等待人工审批或确认。
    WaitingApproval,
    /// 最近一轮执行异常结束。
    Error,
    /// 已归档折叠。
    Archived,
}

/// 单个可选模型信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ModelInfo {
    /// 传递给 CLI 的真实模型 ID（如 `grok-4.7-medium`）。
    pub id: String,
    /// 面向界面展示的友好名称。
    pub label: String,
}

/// 厂商驱动运行态探测信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ProviderInfo {
    pub kind: ProviderKind,
    pub label: String,
    /// 本机是否检测到可用 CLI。
    pub available: bool,
    pub version: Option<String>,
    pub models: Vec<ModelInfo>,
    pub default_model: Option<String>,
}

/// 统一会话实体（单聊与总控/小弟共用同一数据结构）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub provider: ProviderKind,
    pub model: String,
    pub cwd: String,
    pub permission: PermissionMode,
    pub status: SessionStatus,
    /// 对应底层 CLI 自带的持久化会话 ID（用于服务重启后无感续聊）。
    pub external_id: Option<String>,
    /// 若为总控派出的小弟，指向父会话 ID；普通会话为空。
    pub parent_id: Option<String>,
    pub archived: bool,
    /// 当前上下文已使用 token 数（若厂商上报）。
    #[ts(type = "number | null")]
    pub context_used: Option<u64>,
    /// 模型上下文上限 token 数（若已知）。
    #[ts(type = "number | null")]
    pub context_limit: Option<u64>,
    #[ts(type = "number")]
    pub created_at: i64,
    #[ts(type = "number")]
    pub updated_at: i64,
}

/// 忙时排队等待发送的用户消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct QueuedMessage {
    pub id: String,
    pub text: String,
    #[ts(type = "number")]
    pub queued_at: i64,
}

/// 工具审批决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ApprovalDecision {
    Allow,
    Deny,
}

/// 待人工确认的工具审批请求。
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

/// 会话支持的斜杠命令描述。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
}

/// 目录选择与文件列表条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct DirEntryInfo {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
}

/// 可从本机终端导入的历史会话候选。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct TerminalSessionCandidate {
    pub external_id: String,
    pub provider: ProviderKind,
    pub cwd: String,
    pub title: String,
    #[ts(type = "number")]
    pub updated_at: i64,
}

/// 已配对设备权限级别。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum DeviceLevel {
    /// 只读查看。
    Read,
    /// 正常对话与控制。
    #[default]
    Write,
    /// 管理设备、配对码与系统设置。
    Admin,
}

/// 已配对设备元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub level: DeviceLevel,
    #[ts(type = "number")]
    pub paired_at: i64,
    #[ts(type = "number")]
    pub last_seen_at: i64,
}

/// 后台节点基础信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ServerInfo {
    pub node_id: String,
    pub name: String,
    pub version: String,
    pub platform: String,
}

/// 厂商账号与运行环境配置（第 1 期预留抽象模型，第 3 期完善多账号与代理）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct AccountProfile {
    pub id: String,
    pub provider: ProviderKind,
    pub label: String,
    /// 隔离账号配置目录（避免污染用户本机默认目录）。
    pub home_dir: Option<String>,
    /// API 中转地址（密钥不进协议与响应）。
    pub api_base_url: Option<String>,
    /// 账号级独立代理地址。
    pub proxy_url: Option<String>,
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
