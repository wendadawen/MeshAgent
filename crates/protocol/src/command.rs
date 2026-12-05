//! 客户端与后台服务之间的强类型指令（Command）与响应（Reply）。

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::event::EventEnvelope;
use crate::model::{
    ApprovalDecision, ApprovalRequest, DeviceInfo, DeviceLevel, DirEntryInfo, PermissionMode,
    ProviderInfo, ProviderKind, QueuedMessage, ServerInfo, Session, SlashCommand,
    TerminalSessionCandidate,
};

/// 统一结构化错误载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ErrorPayload {
    /// 稳定错误码（如 `not_found`、`unauthorized`、`provider_unavailable`、`invalid_input`）。
    pub code: String,
    /// 面向用户的清晰错误说明。
    pub message: String,
}

impl ErrorPayload {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// RPC 调用结果（前后端统一判别联合体）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "status", content = "data", rename_all = "snake_case")]
#[ts(export)]
pub enum RpcResult {
    Ok(Box<Reply>),
    Err(ErrorPayload),
}

/// 客户端向后台发起的所有操作指令。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum Command {
    /// 心跳连通性探测。
    Ping,
    /// 获取当前节点基础信息。
    ServerInfo,
    /// 生成一次性设备配对码。
    CreatePairingCode { level: DeviceLevel },
    /// 使用一次性配对码换取设备凭证。
    RedeemPairingCode { code: String, device_name: String },
    /// 列出已配对设备。
    ListDevices,
    /// 撤销指定设备凭证（一键踢下线）。
    RevokeDevice { device_id: String },
    /// 列出全部已注册 Agent 厂商及其本机可用状态与模型清单。
    ListProviders,
    /// 列出本机目录用于新建会话时选择项目路径。
    ListDirs { path: Option<String> },
    /// 查询会话列表（支持按关键词搜索与控制是否含归档会话）。
    ListSessions {
        include_archived: bool,
        query: Option<String>,
    },
    /// 新建会话。
    CreateSession {
        provider: ProviderKind,
        model: Option<String>,
        cwd: String,
        title: Option<String>,
        permission: Option<PermissionMode>,
    },
    /// 获取单个会话完整详情（元数据、历史事件流、排队消息、待审批请求）。
    GetSession { session_id: String },
    /// 发送消息；`steer = true` 表示若当前正在执行则中断并立刻纠偏，否则排入队列。
    SendMessage {
        session_id: String,
        text: String,
        steer: bool,
    },
    /// 取消队列中尚未发送的消息。
    CancelQueuedMessage {
        session_id: String,
        queue_id: String,
    },
    /// 打断当前正在执行的轮次。
    InterruptSession { session_id: String },
    /// 响应工具审批请求。
    RespondApproval {
        session_id: String,
        approval_id: String,
        decision: ApprovalDecision,
    },
    /// 切换会话使用的模型（下一轮生效）。
    SetSessionModel { session_id: String, model: String },
    /// 切换会话权限档位。
    SetSessionPermission {
        session_id: String,
        permission: PermissionMode,
    },
    /// 修改会话标题。
    RenameSession { session_id: String, title: String },
    /// 归档或取消归档会话。
    ArchiveSession { session_id: String, archived: bool },
    /// 触发上下文压缩（`/compact`）。
    CompactSession { session_id: String },
    /// 获取会话支持的斜杠命令清单。
    ListSlashCommands { session_id: String },
    /// 扫描本机终端中可导入的历史会话。
    ListTerminalSessions { provider: ProviderKind },
    /// 将本机终端历史会话导入 MeshAgent 管理。
    ImportTerminalSession {
        provider: ProviderKind,
        external_id: String,
        cwd: String,
        title: Option<String>,
    },
    /// 生成在本机终端中续聊当前会话的命令。
    GetResumeCommand { session_id: String },
    /// 拉取指定序号之后的全部增量事件（断线续传核心指令）。
    EventsSince {
        #[ts(type = "number")]
        since_seq: u64,
        limit: Option<u32>,
    },
}

/// 对应指令的强类型返回载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum Reply {
    Ok,
    Pong {
        #[ts(type = "number")]
        server_time: i64,
    },
    ServerInfo(ServerInfo),
    PairingCode {
        code: String,
        #[ts(type = "number")]
        expires_at: i64,
    },
    Paired {
        device: DeviceInfo,
        token: String,
    },
    Devices {
        devices: Vec<DeviceInfo>,
    },
    Providers {
        providers: Vec<ProviderInfo>,
    },
    Dirs {
        current: String,
        parent: Option<String>,
        entries: Vec<DirEntryInfo>,
    },
    Sessions {
        sessions: Vec<Session>,
    },
    Session(Box<Session>),
    SessionDetail {
        session: Box<Session>,
        events: Vec<EventEnvelope>,
        queue: Vec<QueuedMessage>,
        pending_approvals: Vec<ApprovalRequest>,
    },
    MessageAccepted {
        queued: bool,
        queue_id: Option<String>,
    },
    SlashCommands {
        commands: Vec<SlashCommand>,
    },
    TerminalSessions {
        candidates: Vec<TerminalSessionCandidate>,
    },
    ResumeCommand {
        command: String,
    },
    Events {
        events: Vec<EventEnvelope>,
        #[ts(type = "number")]
        latest_seq: u64,
    },
}
