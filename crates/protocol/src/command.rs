//! Link 与 Hub 服务之间的强类型指令（Command）与响应（Reply）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::collab::CollabChild;
use crate::error::ErrorPayload;
use crate::event::EventEnvelope;
use crate::model::{
    ApprovalDecision, ApprovalRequest, DirEntryInfo, ExternalMcpServer, HubSettings,
    ImageAttachment, LinkInfo, LinkLevel, PermissionMode, ProviderInfo, ProviderKind,
    ProviderQuota, QuestionRequest, QueuedMessage, ServerInfo, Session, SessionProcessInfo,
    SessionRoster, SessionStats,
};
use crate::workspace::{
    BgTaskInfo, CdpTargetInfo, FileChunk, FileContent, FileEntry, FileSearchMatch, GitBranchInfo,
    GitCommitDetail, GitCommitInfo, GitStatusFile, SessionProcessEntry, WebBrowserInfo,
    WebCdpInputEvent, WebCdpNavAction, WebDownloadInfo,
};

/// 新配对统一平等，省略 `CreatePairingCode.level` 时默认 `Admin`。
fn default_pairing_level() -> LinkLevel {
    LinkLevel::Admin
}

/// RPC 调用结果（前后端统一判别联合体）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "status", content = "data", rename_all = "snake_case")]
pub enum RpcResult {
    Ok(Box<Reply>),
    Err(ErrorPayload),
}

/// Link 向 Hub 发起的所有操作指令。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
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
        /// 更新全局允许主 Agent 调度的模型清单（省略保持不变；显式传空集合清空授权）。
        #[serde(default)]
        #[ts(optional)]
        delegated_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
        /// 修改 WSS 中继地址；传入空字符串表示清空并关闭远程中继。
        #[serde(default)]
        relay_url: Option<String>,
        /// 更新各厂商自动压缩策略（空字符串表示恢复该厂商 CLI 默认值）。
        #[serde(default)]
        #[ts(optional)]
        auto_compact: Option<BTreeMap<ProviderKind, String>>,
    },
    /// 生成一次性 Link 配对码（新配对统一平等，默认 `Admin`；显式传 `Write` 将被拒绝）。
    CreatePairingCode {
        #[serde(default = "default_pairing_level")]
        level: LinkLevel,
    },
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
    /// 调整指定 Link 的权限级别（仅用于管理员明确批准旧版读写 Link 升级为平等管理级，禁止降级）。
    UpdateLinkLevel { link_id: String, level: LinkLevel },
    /// 列出全部已注册 Agent 厂商及其本机可用状态与模型清单（`force_refresh` 跳过短缓存强制重探）。
    ListProviders {
        #[serde(default)]
        force_refresh: bool,
    },
    /// 查询各厂商本机登录态、官方剩余额度与本地用量统计（可按厂商过滤）。
    ProbeProviderQuotas {
        #[serde(default)]
        provider: Option<ProviderKind>,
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
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
        #[serde(default)]
        fast: bool,
        #[serde(default)]
        thinking: bool,
        #[serde(default)]
        #[ts(optional)]
        context_tier: Option<String>,
        #[serde(default)]
        cwd: Option<String>,
        title: Option<String>,
        permission: Option<PermissionMode>,
        /// 可选的初始子会话编组配置。
        #[serde(default)]
        #[ts(optional)]
        roster: Option<SessionRoster>,
        #[serde(default)]
        #[ts(optional)]
        idempotency_key: Option<String>,
    },
    /// 会话中途无损切换执行 Agent（仅空闲/出错态允许）。
    SwitchSessionAgent {
        session_id: String,
        provider: ProviderKind,
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
        #[serde(default)]
        fast: bool,
        #[serde(default)]
        thinking: bool,
        #[serde(default)]
        #[ts(optional)]
        context_tier: Option<String>,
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
    /// 发送消息；忙时 `steer = true` 请求原生插话，明确不支持时排队，绝不中断当前轮。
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
    /// 仅在空闲时将排队中的一条消息移出并发送，忙时保留原队列。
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
    /// 停止全部：打断顶层主会话及其全部仍直属且未归档子会话（不影响已脱离会话与后台任务）。
    InterruptSessionAll { session_id: String },
    /// 将未归档子会话脱离原父会话成为独立普通会话（保留原历史、目录与原生线程）。
    DetachSession { session_id: String },
    /// 只读分页读取某轮协作的受限事件快照（严格截断至 `[start_seq, end_seq]`，绝不消费 `handled_at`）。
    GetCollabTurnEvents {
        parent_id: String,
        child_id: String,
        turn_id: String,
        #[serde(default)]
        #[ts(optional, type = "number | null")]
        after_seq: Option<u64>,
        #[serde(default)]
        #[ts(optional = nullable)]
        limit: Option<u32>,
    },
    /// 响应工具审批请求。
    RespondApproval {
        session_id: String,
        approval_id: String,
        decision: ApprovalDecision,
    },
    /// 仅人可选定一个来源，授予当前请求一次只读快照；截止序号由 Hub 在授权落盘时确定。
    GrantHistory {
        session_id: String,
        approval_id: String,
        source_session_id: String,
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
        #[serde(default)]
        #[ts(optional)]
        context_tier: Option<String>,
    },
    /// 切换会话权限档位。
    SetSessionPermission {
        session_id: String,
        permission: PermissionMode,
    },
    /// 更新顶层会话的子会话编组配置。
    SetSessionRoster {
        session_id: String,
        roster: SessionRoster,
    },
    /// 列出 Hub 通用外部 MCP 配置。
    ListExternalMcps,
    /// 新增或更新外部 MCP 配置（仅管理级 Link 可操作）。
    SaveExternalMcp { server: ExternalMcpServer },
    /// 删除外部 MCP 配置（仅管理级 Link 可操作）。
    DeleteExternalMcp { name: String },
    /// 修改会话标题。
    RenameSession { session_id: String, title: String },
    /// 归档或取消归档会话。
    ArchiveSession { session_id: String, archived: bool },
    /// 置顶或取消置顶顶层会话（在 Hub 持久化并实时同步至全部已连接端）。
    PinSession { session_id: String, pinned: bool },
    /// 将会话标记为已读（在 Hub 持久化并实时广播至全部已连接端，同步消除未读完成勾）。
    MarkSessionRead { session_id: String },
    /// 触发上下文压缩（`/compact`）。
    CompactSession { session_id: String },
    /// 列出当前 Hub 下所有存活的后台 CLI 子进程（PID、内存、闲置时长）。
    ListProcesses,
    /// 手动启动（预热）单个会话的后台 CLI 子进程。
    WakeSession { session_id: String },
    /// 手动休眠单个会话的空闲后台 CLI 子进程（保留会话与续聊 ID）。
    SleepSession { session_id: String },
    /// 拉取指定序号之后的全部增量事件（断线续传核心指令）。
    EventsSince {
        #[ts(type = "number")]
        since_seq: u64,
        limit: Option<u32>,
    },
    /// 第 5 期：列出工作区目录文件（路径相对会话根目录）。
    WorkspaceListFiles {
        session_id: String,
        path: Option<String>,
    },
    /// 第 5 期：只读预览工作区单个文件内容。
    WorkspaceReadFile { session_id: String, path: String },
    /// 从原始文件读取有界分片，首次请求 revision 为空。
    WorkspaceReadFileChunk {
        session_id: String,
        path: String,
        #[ts(type = "number")]
        offset: u64,
        revision: Option<String>,
    },
    /// 管理员对会话引用的单个外部文件设置只读共享授权。
    WorkspaceSetFileShared {
        session_id: String,
        path: String,
        shared: bool,
    },
    /// 第 5 期：按文件名或文件内容搜索工作区。
    WorkspaceSearchFiles {
        session_id: String,
        query: String,
        #[serde(default)]
        search_content: bool,
    },
    /// 查询工作区 Git 分支列表（含本地与远程）、未提交文件列表与拓扑提交图（支持按分支与关键词筛选）。
    WorkspaceGitGraph {
        session_id: String,
        limit: Option<u32>,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        search: Option<String>,
    },
    /// 查询工作区未提交改动的有界 diff（`path` 为空时返回全部未提交 diff）。
    WorkspaceGitDiff {
        session_id: String,
        path: Option<String>,
        #[serde(default)]
        staged: bool,
    },
    /// 查询单次 Git 提交的改动文件与有界 diff。
    WorkspaceGitCommit { session_id: String, sha: String },
    /// 查询当前会话的真实操作系统进程树（Agent CLI 及其派生子进程）。
    SessionProcessTree { session_id: String },
    /// 优雅终止当前会话进程树中的指定派生子进程（仅管理员可用，禁止终止根进程）。
    KillSessionProcess { session_id: String, pid: u32 },
    /// 列出当前会话的 Hub 托管后台任务与定时唤醒（运行中与最近完成）。
    BgTaskList { session_id: String },
    /// 读取指定托管后台任务的尾部输出日志。
    BgTaskLog { session_id: String, task_id: String },
    /// 停止运行中的托管后台任务或取消待触发定时器（仅管理员可用）。
    BgTaskStop { session_id: String, task_id: String },
    /// 读取 Hub 服务日志尾部内容（仅管理员可调用，桌面端与手机端通用排障）。
    ReadServerLog { tail_lines: Option<u32> },
    /// 确保 Hub 宿主机真实浏览器已就绪（按根会话隔离标签页列表，同时共享登录态）。
    WebBrowserEnsure {
        #[serde(default)]
        session_id: Option<String>,
    },
    /// 列出 Hub 本机 CDP 调试端口上归属指定根会话的浏览器标签页（空则返回全部）。
    WebCdpTargets {
        port: u16,
        #[serde(default)]
        session_id: Option<String>,
    },
    /// 在 Hub 宿主机浏览器中新建标签页并归属至指定根会话（网址为空则打开空白页）。
    WebCdpNewTab {
        port: u16,
        url: Option<String>,
        #[serde(default)]
        session_id: Option<String>,
    },
    /// 关闭 Hub 宿主机浏览器中的指定标签页。
    WebCdpCloseTab { port: u16, target_id: String },
    /// 附着指定 CDP 页面并开启按需 screencast 推流（支持动态视口与高分屏缩放）。
    WebCdpAttach {
        session_id: String,
        tab_id: String,
        ws_url: String,
        max_width: u32,
        max_height: u32,
        #[serde(default)]
        #[ts(optional)]
        device_scale_factor: Option<u8>,
        #[serde(default)]
        #[ts(optional)]
        mobile: Option<bool>,
    },
    /// 动态调整已附着 CDP 页面的视口尺寸、缩放比与移动端模式（零重连即时重排）。
    WebCdpResize {
        tab_id: String,
        width: u32,
        height: u32,
        #[serde(default)]
        #[ts(optional)]
        device_scale_factor: Option<u8>,
        #[serde(default)]
        #[ts(optional)]
        mobile: Option<bool>,
    },
    /// 断开指定网页标签的 CDP 推流。
    WebCdpDetach { tab_id: String },
    /// 向已附着的 CDP 页面派发键鼠输入事件（人与 Agent 无锁同屏操作）。
    WebCdpInput {
        tab_id: String,
        input: WebCdpInputEvent,
    },
    /// 控制已附着的 CDP 页面导航（跳转/后退/前进/刷新）。
    WebCdpNavigate {
        tab_id: String,
        action: WebCdpNavAction,
    },
    /// 提取已附着 CDP 页面的当前选中文本（`selection_only = true`）或整页可见正文（供复制与手机阅读）。
    WebCdpExtractText {
        tab_id: String,
        #[serde(default)]
        selection_only: bool,
    },
    /// 查询根会话内浏览器下载的附件及进度。
    WebDownloadList { session_id: String },
    /// 读取已下载完成的浏览器附件原始分片。
    WebDownloadRead {
        session_id: String,
        download_id: String,
        #[ts(type = "number")]
        offset: u64,
        revision: Option<String>,
    },
    /// 取消未完成的浏览器下载，或移除已完成的暂存附件。
    WebDownloadRemove {
        session_id: String,
        download_id: String,
    },
}

/// 对应指令的强类型返回载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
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
    Quotas {
        quotas: Vec<ProviderQuota>,
    },
    Dirs {
        current: String,
        parent: Option<String>,
        entries: Vec<DirEntryInfo>,
        /// 当前目录可浏览但不能用于新建会话时，给出原因。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        selection_error: Option<String>,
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
        /// 顶层会话的协作子会话及轮次状态快照（仅顶层最新页下发，向前翻页或子会话省略/为空）。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<CollabChild>>", optional)]
        collab: Vec<CollabChild>,
    },
    /// 单轮协作的只读受限事件快照分页结果。
    CollabTurnEvents {
        events: Vec<EventEnvelope>,
        #[serde(default)]
        has_more: bool,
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
    ExternalMcps {
        servers: Vec<ExternalMcpServer>,
    },
    WorkspaceFiles {
        entries: Vec<FileEntry>,
    },
    WorkspaceFile(FileContent),
    FileChunk(FileChunk),
    WebDownloads {
        downloads: Vec<WebDownloadInfo>,
    },
    WorkspaceSearch {
        matches: Vec<FileSearchMatch>,
    },
    WorkspaceGitGraph {
        current_branch: Option<String>,
        dirty_count: u32,
        #[serde(default)]
        dirty_files: Vec<GitStatusFile>,
        branches: Vec<GitBranchInfo>,
        commits: Vec<GitCommitInfo>,
    },
    WorkspaceGitDiff {
        diff: String,
        truncated: bool,
    },
    WorkspaceGitCommit(GitCommitDetail),
    SessionProcessTree {
        processes: Vec<SessionProcessEntry>,
    },
    BgTasks {
        tasks: Vec<BgTaskInfo>,
    },
    BgTaskLog {
        task_id: String,
        log: String,
        truncated: bool,
    },
    ServerLog {
        path: String,
        content: String,
        truncated: bool,
        #[ts(type = "number")]
        size_bytes: u64,
    },
    WebBrowser(WebBrowserInfo),
    WebCdpTargets {
        targets: Vec<CdpTargetInfo>,
    },
    WebCdpTarget(CdpTargetInfo),
    WebCdpText {
        text: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn quota_keeps_official_balance_without_local_usage_or_cost() {
        let bucket = crate::QuotaBucket {
            label: "本账期".into(),
            source: crate::QuotaSource::Official,
            remaining_percent: None,
            resets_at: Some(1234),
            detail: Some("余额 $4.84".into()),
        };
        let data = serde_json::to_value(bucket).unwrap();
        assert_eq!(
            data,
            json!({
                "label": "本账期", "source": "official", "remaining_percent": null,
                "resets_at": 1234, "detail": "余额 $4.84"
            })
        );
    }

    #[test]
    fn retired_controls_cannot_be_dispatched_by_a_link() {
        for action in [
            "session_usage_ranking",
            "clear_session",
            "sleep_idle_sessions",
            "terminal_list",
            "terminal_create",
            "terminal_write",
            "terminal_resize",
            "terminal_close",
            "terminal_snapshot",
        ] {
            let frame = json!({"type":action,"session_id":"test","terminal_id":"example","cols":80,"rows":24,"data_base64":"dGVzdA=="});
            assert!(
                serde_json::from_value::<Command>(frame).is_err(),
                "仍能调用 {action}"
            );
        }
        for action in ["wake_session", "sleep_session", "compact_session"] {
            assert!(
                serde_json::from_value::<Command>(json!({"type": action, "session_id":"test"}))
                    .is_ok()
            );
        }
    }

    #[test]
    fn create_pairing_code_defaults_to_admin_and_preserves_explicit_level() {
        for (raw, level) in [
            (json!({"type": "create_pairing_code"}), LinkLevel::Admin),
            (
                json!({"type": "create_pairing_code", "level": "write"}),
                LinkLevel::Write,
            ),
        ] {
            let parsed: Command = serde_json::from_value(raw).unwrap();
            assert_eq!(parsed, Command::CreatePairingCode { level });
        }
    }
}
