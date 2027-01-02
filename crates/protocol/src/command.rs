//! Link 与 Hub 服务之间的强类型指令（Command）与响应（Reply）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
#[cfg(test)]
use ts_rs::TS;

use crate::error::ErrorPayload;
use crate::model::{
    ApprovalDecision, ClaudeCacheTtlConfig, ExternalMcpServer, ImageAttachment, ModelSelection,
    PermissionMode, ProviderKind, QuestionAnswer,
};
use crate::reply::Reply;
use crate::workspace::GitDiffScope;

/// 拒绝单元指令附带未知字段，避免非法参数被静默忽略。
fn reject_extra_fields<'de, D>(deserializer: D) -> Result<(), D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Empty {}
    Empty::deserialize(deserializer).map(|_| ())
}

/// 单条连接的高频正文与工具事件流过滤模式（不影响状态、回合、审批、提问等轻量控制事件）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum StreamFilter {
    /// 推送全部父会话事件（默认）。
    #[default]
    All,
    /// 仅推送指定会话的正文与工具流（其余会话仅保留状态、回合与通知等轻量事件）。
    Session { session_id: String },
    /// 暂停全部会话的高频正文与工具流（如移动端退回列表或切入后台）。
    None,
}

/// RPC 调用结果（纯 Rust 线协议载荷，不向前端单独导出）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "data", rename_all = "snake_case")]
pub enum RpcResult {
    Ok(Box<Reply>),
    Err(ErrorPayload),
}

/// Link 向 Hub 发起的所有操作指令。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    /// 停止 Hub 服务（停止后只能在 Hub 所在机器上重新启动）。
    #[serde(deserialize_with = "reject_extra_fields")]
    StopHub,
    /// 获取 Hub 可调设置。
    #[serde(deserialize_with = "reject_extra_fields")]
    GetHubSettings,
    /// 修改 Hub 可调设置（未填字段保持不变）。
    UpdateHubSettings {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        idle_minutes: Option<u32>,
        /// 更新全局允许主 Agent 调度的模型清单（省略保持不变；显式传空集合清空授权）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        delegated_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
        /// 更新单会话同时运行（含等待审批）的子代理上限（范围 1..=256；省略保持不变）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        max_running_children: Option<u32>,
        /// 修改 WSS 中继地址；传入空字符串表示清空并关闭远程中继。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        relay_url: Option<String>,
        /// 更新各厂商自动压缩策略（空字符串表示恢复该厂商 CLI 默认值）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        auto_compact: Option<BTreeMap<ProviderKind, String>>,
        /// 更新 Claude Code 主会话与子代理的 Prompt Cache TTL 策略（省略保持不变）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        claude_cache_ttl: Option<ClaudeCacheTtlConfig>,
        /// 开关内置隔离浏览器 MCP（省略保持不变）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        browser_mcp_enabled: Option<bool>,
        /// 更新各厂商隐藏模型黑名单（省略保持不变；显式传空表清空全部隐藏）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        hidden_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
        /// 更新各厂商置顶模型列表（省略保持不变；显式传空表清空全部置顶）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        pinned_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
    },
    /// 生成一次性 Link 配对码，配对后各端平等（拒绝附带未知字段）。
    #[serde(deserialize_with = "reject_extra_fields")]
    CreatePairingCode,
    /// 使用一次性配对码换取 Link 凭证。
    RedeemPairingCode { code: String, link_name: String },
    /// 同机桌面端凭 Hub 私有目录（`0o700`）中的本机密钥经回环连接一键配对，绝不放行局域网或中继来源。
    PairLocalHost { secret: String, link_name: String },
    /// 列出已配对 Link。
    #[serde(deserialize_with = "reject_extra_fields")]
    ListLinks,
    /// 修改发起请求的 Link 自己的名称。
    RenameCurrentLink { name: String },
    /// 撤销指定 Link 凭证（一键踢下线）。
    RevokeLink { link_id: String },
    /// 列出全部已注册 Agent 厂商及其本机可用状态与模型清单（`force_refresh` 跳过短缓存强制重探）。
    ListProviders {
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        force_refresh: bool,
    },
    /// 查询各厂商本机登录态、官方剩余额度与本地用量统计（可按厂商过滤）。
    ProbeProviderQuotas {
        #[serde(default)]
        provider: Option<ProviderKind>,
    },
    /// 列出 Hub 本机目录用于新建会话时选择项目路径。
    ListDirs {
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        after: Option<String>,
    },
    /// 查询会话列表。
    ListSessions { include_archived: bool },
    /// 跨会话全文搜索（基于 Hub SQLite FTS5 索引标题、路径与对话正文）。
    SearchSessions {
        query: String,
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        include_archived: bool,
        #[serde(default)]
        limit: Option<u32>,
    },
    /// 同步本连接当前聚焦的会话、前台/桌面端身份与高频流过滤模式（兼顾多端防重通知与省流过滤）。
    SetFocus {
        #[serde(default)]
        session_id: Option<String>,
        active: bool,
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        desktop: bool,
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        stream: StreamFilter,
    },
    /// 新建会话（`cwd` 为空表示无项目，后台自动分配独立沙箱目录）。
    CreateSession {
        provider: ProviderKind,
        #[serde(flatten)]
        selection: ModelSelection,
        #[serde(default)]
        cwd: Option<String>,
        title: Option<String>,
        permission: Option<PermissionMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        idempotency_key: Option<String>,
    },
    /// 会话中途无损切换执行 Agent（仅空闲/出错态允许）。
    SwitchSessionAgent {
        session_id: String,
        provider: ProviderKind,
        #[serde(flatten)]
        selection: ModelSelection,
    },
    /// 当前 Hub 全部未归档会话中等待真人处理的请求，不读取历史或统计。
    #[serde(deserialize_with = "reject_extra_fields")]
    ListPending,
    /// 仅查询父会话的协作概况，不读取正文，也不消费回执。
    GetCollabSnapshot { parent_id: String },
    /// 获取单个会话详情与最新一段历史事件流（`limit` 控制每页事件上限，向前翻页请使用 `GetSessionHistory`）。
    GetSession {
        session_id: String,
        #[serde(default)]
        limit: Option<u32>,
    },
    /// 向前翻页读取轻量历史事件片段，仅返回事件与 `has_more`。
    GetSessionHistory {
        session_id: String,
        #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
        #[cfg_attr(test, ts(type = "number"))]
        before_seq: u64,
        #[serde(default)]
        limit: Option<u32>,
    },
    /// 发送消息。turn_id 指向插话对象，非插话时指向要重试的失败轮次。
    SendMessage {
        session_id: String,
        text: String,
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        images: Vec<ImageAttachment>,
        steer: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        idempotency_key: Option<String>,
    },
    /// 立即发送排队中的指定消息：空闲态直接发送；忙态打断当前轮次，收尾后立刻启动。
    PromoteQueuedMessage {
        session_id: String,
        queue_id: String,
        /// 同一次操作在断线补发时沿用，Hub 据此只执行一次。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        idempotency_key: Option<String>,
    },
    /// 取消队列中尚未发送的消息。
    CancelQueuedMessage {
        session_id: String,
        queue_id: String,
        /// 同一次操作在断线补发时沿用，Hub 据此只执行一次。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        idempotency_key: Option<String>,
    },
    /// 原地修改排队中尚未发送的消息正文。
    UpdateQueuedMessage {
        session_id: String,
        queue_id: String,
        text: String,
    },
    /// 继续：本轮正在等待自动继续时立即执行；排队队列处于搁置态时恢复（空闲态立即出队启动）。
    ResumeQueue { session_id: String },
    /// 打断当前正在执行的轮次。
    InterruptSession {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        turn_id: Option<String>,
    },
    /// 只读分页读取某轮协作的受限事件快照（严格截断至 `[start_seq, end_seq]`，绝不消费 `handled_at`）。
    GetCollabTurnEvents {
        parent_id: String,
        child_id: String,
        turn_id: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::serde_util::deserialize_opt_safe_u64"
        )]
        #[cfg_attr(test, ts(optional, type = "number | null"))]
        after_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        limit: Option<u32>,
    },
    /// 响应工具审批请求；拒绝时可附带简短说明，由服务端立即转为纠偏指令发送。
    RespondApproval {
        session_id: String,
        approval_id: String,
        decision: ApprovalDecision,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        reason: Option<String>,
        /// 同一次操作在断线补发时沿用，Hub 据此只执行一次。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        idempotency_key: Option<String>,
    },
    /// 回答 Agent 发起的提问。
    RespondQuestion {
        session_id: String,
        question_id: String,
        answer: Vec<QuestionAnswer>,
        /// 同一次操作在断线补发时沿用，Hub 据此只执行一次。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        idempotency_key: Option<String>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        context_tier: Option<String>,
    },
    /// 切换会话权限档位。
    SetSessionPermission {
        session_id: String,
        permission: PermissionMode,
    },
    /// 列出 Hub 通用外部 MCP 配置。
    #[serde(deserialize_with = "reject_extra_fields")]
    ListExternalMcps,
    /// 新增或更新外部 MCP 配置；改名时带上原名称，旧项在同一事务里删除。
    SaveExternalMcp {
        server: ExternalMcpServer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        previous_name: Option<String>,
    },
    /// 删除外部 MCP 配置。
    DeleteExternalMcp { name: String },
    /// 修改会话标题。
    RenameSession { session_id: String, title: String },
    /// 归档或取消归档会话。
    ArchiveSession { session_id: String, archived: bool },
    /// 置顶或取消置顶顶层会话（在 Hub 持久化并实时同步至全部已连接端）。
    PinSession { session_id: String, pinned: bool },
    /// 按传入顺序重排置顶顶层会话（在 Hub 持久化并实时同步至全部已连接端）。
    ReorderPinnedSessions { session_ids: Vec<String> },
    /// 将会话标记为已读（在 Hub 持久化并实时广播至全部已连接端，同步消除未读完成勾）。
    MarkSessionRead {
        session_id: String,
        /// 仅确认用户实际看到的会话版本。
        #[cfg_attr(test, ts(type = "number"))]
        updated_at: i64,
    },
    /// 触发上下文压缩（`/compact`）。
    CompactSession { session_id: String },
    /// 列出当前 Hub 下所有存活的后台 CLI 子进程（PID、内存、闲置时长）。
    #[serde(deserialize_with = "reject_extra_fields")]
    ListProcesses,
    /// 手动启动（预热）单个会话的后台 CLI 子进程。
    WakeSession { session_id: String },
    /// 手动休眠单个会话的空闲后台 CLI 子进程（保留会话与续聊 ID）。
    SleepSession { session_id: String },
    /// 列出工作区目录文件（路径相对会话根目录）。
    WorkspaceListFiles {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        after: Option<String>,
        session_id: String,
        path: Option<String>,
    },
    /// 只读预览工作区单个文件内容。
    WorkspaceReadFile { session_id: String, path: String },
    /// 从原始文件读取有界分片，首次请求 revision 为空。
    WorkspaceReadFileChunk {
        session_id: String,
        path: String,
        #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
        #[cfg_attr(test, ts(type = "number"))]
        offset: u64,
        revision: Option<String>,
    },
    /// 从 `start` 行起读取一段文本。`rev` 为空读磁盘，空串读暂存区，提交哈希读该次提交。
    WorkspaceReadLines {
        session_id: String,
        path: String,
        #[serde(default)]
        path_in_repo: bool,
        rev: Option<String>,
        #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
        #[cfg_attr(test, ts(type = "number"))]
        start: u64,
    },
    /// 统一搜索工作区（文件名优先并兼顾文本内容）。
    WorkspaceSearchFiles { session_id: String, query: String },
    /// 查询工作区 Git 分支列表（含本地与远程）、未提交文件列表与拓扑提交图（支持按分支与关键词筛选）。
    WorkspaceGitGraph {
        session_id: String,
        limit: Option<u32>,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        search: Option<String>,
        /// 只看比这个分支多出来的提交（`base_ref..branch`，`branch` 缺省为 `HEAD`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        base_ref: Option<String>,
    },
    /// 查询工作区或提交区间的有界 diff（`path` 为空时返回工作区全部改动）。
    WorkspaceGitDiff {
        session_id: String,
        path: Option<String>,
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        scope: GitDiffScope,
        /// 传入 `path` 是否已为相对 Git 仓库根目录路径（`Git` 页为 `true`，文件页/变更卡相对会话 cwd 为 `false`）。
        #[serde(
            default,
            skip_serializing_if = "std::ops::Not::not",
            deserialize_with = "crate::serde_util::null_as_default"
        )]
        #[cfg_attr(test, ts(as = "Option<bool>", optional))]
        path_in_repo: bool,
        /// 可选回合起点 `HEAD` 哈希（配合 `head_sha` 在 `scope = Auto` 且工作区干净时展示本轮精确净提交差异）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        base_sha: Option<String>,
        /// 可选回合终点 `HEAD` 哈希。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        head_sha: Option<String>,
    },
    /// 查询单次 Git 提交的改动文件与有界 diff（传入 `path` 时仅拉取单文件 diff）。
    WorkspaceGitCommit {
        session_id: String,
        sha: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        path: Option<String>,
    },
    /// 查询当前分支相对切出/指定基线分支（`merge-base` 至当前工作区）的总体净改动。
    WorkspaceGitCompare {
        session_id: String,
        #[serde(default)]
        base_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        path: Option<String>,
        /// 为 `true` 且 `path` 为空时返回全量有界总 diff；为 `false` 且 `path` 为空时仅返回文件统计清单。
        #[serde(
            default,
            skip_serializing_if = "std::ops::Not::not",
            deserialize_with = "crate::serde_util::null_as_default"
        )]
        #[cfg_attr(test, ts(as = "Option<bool>", optional))]
        include_diff: bool,
    },
    /// 查询当前会话的真实操作系统进程树（Agent CLI 及其派生子进程）。
    SessionProcessTree { session_id: String },
    /// 优雅终止当前会话进程树中的指定派生子进程（禁止终止根进程）。
    KillSessionProcess { session_id: String, pid: u32 },
    /// 列出当前会话的 Hub 托管后台任务与定时唤醒（运行中与最近完成）。
    BgTaskList { session_id: String },
    /// 读取指定托管后台任务的尾部输出日志。
    BgTaskLog { session_id: String, task_id: String },
    /// 停止运行中的托管后台任务或取消待触发定时器。
    BgTaskStop { session_id: String, task_id: String },
    /// 读取 Hub 服务日志尾部内容（桌面端与手机端通用排障）。
    ReadServerLog { tail_lines: Option<u32> },
    /// 查询 Hub 数据目录各分类磁盘占用（数据库、浏览器缓存、快照输出、日志）。
    #[serde(deserialize_with = "reject_extra_fields")]
    GetHubStorage,
    /// 一键清理 Hub 冗余缓存、浏览器快照与历史僵尸记录并执行数据库压缩（不动活跃会话与浏览器登录态）。
    #[serde(deserialize_with = "reject_extra_fields")]
    CleanupHubStorage,
    /// 桌面端向同机 Hub 注册或注销其内置 Chromium 的回环 CDP 代理端口与一次性令牌（`port = 0` 表示注销）。
    RegisterDesktopBrowser {
        port: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        token: Option<String>,
    },
    /// 远程只读拉取当前会话在桌面端内置浏览器中打开的网页画面快照（按会话严格隔离）。
    WebRemoteSnapshot {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        tab_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        max_width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        quality: Option<u8>,
    },
}

#[path = "command_debug.rs"]
mod debug;

#[cfg(test)]
#[path = "command_tests.rs"]
mod tests;
