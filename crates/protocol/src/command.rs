//! Link 与 Hub 服务之间的强类型指令（Command）与响应（Reply）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::ErrorPayload;
use crate::event::EventEnvelope;
use crate::model::{
    AccountProfile, AccountQuota, ApprovalDecision, ApprovalRequest, DirEntryInfo, HubSettings,
    ImageAttachment, LinkInfo, LinkLevel, PermissionMode, ProviderInfo, ProviderKind, ProxyEntry,
    QuestionRequest, QueuedMessage, ServerInfo, Session, SessionProcessInfo, SessionStats,
};

/// RPC 调用结果（前后端统一判别联合体）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "status", content = "data", rename_all = "snake_case")]
#[ts(export)]
pub enum RpcResult {
    Ok(Box<Reply>),
    Err(ErrorPayload),
}

/// Link 向 Hub 发起的所有操作指令。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum Command {
    /// 心跳连通性探测。
    Ping,
    /// 获取当前 Hub 基础信息。
    ServerInfo,
    /// 停止 Hub 服务（停止后只能在 Hub 所在机器上重新启动）。
    StopHub,
    /// 获取 Hub 可调设置。
    GetHubSettings,
    /// 修改 Hub 可调设置（未填字段保持不变）。
    UpdateHubSettings {
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        idle_minutes: Option<u32>,
        #[serde(default)]
        enabled_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
        /// 修改 WSS 中继地址；传入空字符串表示清空并关闭远程中继。
        #[serde(default)]
        relay_url: Option<String>,
        /// 更新出口代理池列表。
        #[serde(default)]
        proxies: Option<Vec<ProxyEntry>>,
        /// 更新各厂商自动压缩策略（空字符串表示恢复该厂商 CLI 默认值）。
        #[serde(default)]
        #[ts(optional)]
        auto_compact: Option<BTreeMap<ProviderKind, String>>,
    },
    /// 生成一次性 Link 配对码。
    CreatePairingCode { level: LinkLevel },
    /// 使用一次性配对码换取 Link 凭证。
    RedeemPairingCode { code: String, link_name: String },
    /// 列出已配对 Link。
    ListLinks,
    /// 获取发起请求的 Link 自己的信息。
    CurrentLink,
    /// 修改发起请求的 Link 自己的名称。
    RenameCurrentLink { name: String },
    /// 撤销指定 Link 凭证（一键踢下线）。
    RevokeLink { link_id: String },
    /// 调整指定 Link 的权限级别（仅管理级可操作，禁止降级最后一个管理级 Link）。
    UpdateLinkLevel { link_id: String, level: LinkLevel },
    /// 列出全部已注册 Agent 厂商及其本机可用状态与模型清单（`force_refresh` 跳过短缓存强制重探）。
    ListProviders {
        #[serde(default)]
        force_refresh: bool,
    },
    /// 列出全部已配置的隔离账号与默认账号策略。
    ListAccounts,
    /// 新增或修改账号配置（`api_key` 仅写入 Hub 私有密钥库，传 `Some("")` 清空密钥）。
    SaveAccount {
        profile: AccountProfile,
        #[serde(default)]
        api_key: Option<String>,
    },
    /// 删除指定账号配置并清理其私有密钥。
    DeleteAccount { account_id: String },
    /// 查询账号登录态与多桶额度统计（可按厂商过滤）。
    ProbeAccountQuotas {
        #[serde(default)]
        provider: Option<ProviderKind>,
    },
    /// 测试指定代理连通性、延迟与出口地区（可选校验防国内直连）。
    TestProxy {
        proxy_url: String,
        #[serde(default)]
        block_cn_direct: bool,
    },
    /// 列出 Hub 本机目录用于新建会话时选择项目路径。
    ListDirs { path: Option<String> },
    /// 查询会话列表（支持按关键词搜索与控制是否含归档会话）。
    ListSessions {
        include_archived: bool,
        query: Option<String>,
    },
    /// 新建会话（`cwd` 为空表示无项目，后台自动分配独立沙箱目录）。
    CreateSession {
        provider: ProviderKind,
        #[serde(default)]
        account_id: Option<String>,
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
        #[serde(default)]
        fast: bool,
        #[serde(default)]
        thinking: bool,
        #[serde(default)]
        cwd: Option<String>,
        title: Option<String>,
        permission: Option<PermissionMode>,
        #[serde(default)]
        #[ts(optional)]
        idempotency_key: Option<String>,
    },
    /// 会话中途无损切换执行 Agent 或账号（仅空闲/出错态允许）。
    SwitchSessionAgent {
        session_id: String,
        provider: ProviderKind,
        #[serde(default)]
        account_id: Option<String>,
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
        #[serde(default)]
        fast: bool,
        #[serde(default)]
        thinking: bool,
    },
    /// 获取单个会话详情与分段历史事件流（`before_seq` 为空取最新一段，`limit` 控制每页事件上限）。
    GetSession {
        session_id: String,
        #[serde(default)]
        #[ts(type = "number | null")]
        before_seq: Option<u64>,
        #[serde(default)]
        limit: Option<u32>,
    },
    /// 发送消息；`steer = true` 表示若当前正在执行则中断并立刻纠偏，否则排入队列。
    SendMessage {
        session_id: String,
        text: String,
        #[serde(default)]
        images: Vec<ImageAttachment>,
        steer: bool,
        #[serde(default)]
        #[ts(optional)]
        idempotency_key: Option<String>,
    },
    /// 原子操作：将排队中的一条消息移出队列并立即插话/发送，避免两步 RPC 遇抖动丢消息。
    PromoteQueuedMessage {
        session_id: String,
        queue_id: String,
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
    /// 回答 Agent 发起的提问。
    RespondQuestion {
        session_id: String,
        question_id: String,
        answer: String,
    },
    /// 切换会话使用的模型族、推理强度、快速档与思考模式（运行中下一轮生效）。
    SetSessionModel {
        session_id: String,
        model: String,
        #[serde(default)]
        effort: Option<String>,
        #[serde(default)]
        fast: Option<bool>,
        #[serde(default)]
        thinking: Option<bool>,
    },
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
    /// 清空当前会话上下文并重置底层续聊状态（`/clear`，历史记录仍在 SQLite 保留）。
    ClearSession { session_id: String },
    /// 列出当前 Hub 下所有存活的后台 CLI 子进程（PID、内存、闲置时长）。
    ListProcesses,
    /// 手动启动（预热）单个会话的后台 CLI 子进程。
    WakeSession { session_id: String },
    /// 手动休眠单个会话的空闲后台 CLI 子进程（保留会话与续聊 ID）。
    SleepSession { session_id: String },
    /// 一键休眠当前 Hub 下全部空闲的常驻 CLI 子进程。
    SleepIdleSessions,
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
    HubSettings(HubSettings),
    PairingCode {
        code: String,
        #[ts(type = "number")]
        expires_at: i64,
    },
    Paired {
        link: LinkInfo,
        token: String,
    },
    Links {
        links: Vec<LinkInfo>,
    },
    Link(LinkInfo),
    Providers {
        providers: Vec<ProviderInfo>,
    },
    Accounts {
        accounts: Vec<AccountProfile>,
    },
    Account(AccountProfile),
    Quotas {
        quotas: Vec<AccountQuota>,
    },
    ProxyCheck {
        ok: bool,
        exit_country: Option<String>,
        latency_ms: Option<u32>,
        detail: String,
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
        /// 是否还有更早的历史事件可继续向前翻页。
        #[serde(default)]
        has_more: bool,
        queue: Vec<QueuedMessage>,
        pending_approvals: Vec<ApprovalRequest>,
        #[serde(default)]
        pending_questions: Vec<QuestionRequest>,
        /// 会话权威全量统计与上下文变化曲线（仅首次加载最新页时下发，向前翻页为空）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        stats: Option<SessionStats>,
    },
    MessageAccepted {
        queued: bool,
        queue_id: Option<String>,
    },
    Events {
        events: Vec<EventEnvelope>,
        #[ts(type = "number")]
        latest_seq: u64,
    },
    Processes {
        processes: Vec<SessionProcessInfo>,
    },
    Slept {
        count: u32,
    },
}
