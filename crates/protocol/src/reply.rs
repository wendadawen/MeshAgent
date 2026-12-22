//! Hub 向 Link 返回的强类型响应载荷（Reply）。

use serde::{Deserialize, Serialize};
#[cfg(test)]
use ts_rs::TS;

use crate::collab::CollabChild;
use crate::event::EventEnvelope;
use crate::model::{
    ApprovalRequest, DirEntryInfo, ExternalMcpServer, HubSettings, LinkInfo, ProviderInfo,
    ProviderQuota, QuestionRequest, QueuedMessage, Session, SessionProcessInfo, SessionSearchHit,
    SessionStats,
};
use crate::workspace::{
    BgTaskInfo, CdpTargetInfo, FileChunk, FileContent, FileEntry, FileSearchMatch, GitBranchDiff,
    GitBranchInfo, GitCommitDetail, GitCommitInfo, GitDiffCommitRef, GitDiffSource, GitStatusFile,
    SessionProcessEntry, WebBrowserInfo, WebControlState,
};

/// 对应指令的强类型返回载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    Ok,
    HubSettings(HubSettings),
    PairingCode {
        code: String,
        #[cfg_attr(test, ts(type = "number"))]
        expires_at: i64,
    },
    Paired {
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
        #[cfg_attr(test, ts(optional))]
        selection_error: Option<String>,
    },
    Sessions {
        sessions: Vec<Session>,
    },
    SearchSessions {
        hits: Vec<SessionSearchHit>,
    },
    Session(Box<Session>),
    Pending {
        approvals: Vec<ApprovalRequest>,
        questions: Vec<QuestionRequest>,
    },
    CollabSnapshot {
        collab: Vec<CollabChild>,
    },
    /// 向前翻页只发送事件与游标终止标记，不带实时状态或全量统计。
    SessionHistoryPage {
        events: Vec<EventEnvelope>,
        has_more: bool,
    },
    SessionDetail {
        session: Box<Session>,
        events: Vec<EventEnvelope>,
        /// 是否还有更早的历史事件可继续向前翻页。
        #[serde(default)]
        has_more: bool,
        queue: Vec<QueuedMessage>,
        /// 排队队列当前是否处于搁置态（需用户点击继续或发新消息解除）。
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(test, ts(as = "Option<bool>", optional))]
        queue_held: bool,
        pending_approvals: Vec<ApprovalRequest>,
        #[serde(default)]
        pending_questions: Vec<QuestionRequest>,
        /// 会话权威全量统计与上下文变化曲线（仅首次加载最新页时下发，向前翻页为空）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        stats: Option<SessionStats>,
        /// 顶层会话的协作子会话及轮次状态快照（仅顶层最新页下发，向前翻页或子会话省略/为空）。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(test, ts(as = "Option<Vec<CollabChild>>", optional))]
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
    /// 撤回排队消息后返回包含原始图片附件的完整排队项，供前端无损还原至输入框。
    QueuedMessage {
        message: Box<QueuedMessage>,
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
    WorkspaceSearch {
        matches: Vec<FileSearchMatch>,
    },
    WorkspaceGitGraph {
        current_branch: Option<String>,
        /// 会话工作目录相对 Git 仓库根目录的前缀（仅会话位于子目录时下发，供 Git 页精确映射打开文件路径）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        repo_prefix: Option<String>,
        #[serde(default)]
        dirty_files: Vec<GitStatusFile>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(test, ts(as = "Option<Vec<String>>", optional))]
        dirty_dirs: Vec<String>,
        branches: Vec<GitBranchInfo>,
        commits: Vec<GitCommitInfo>,
    },
    WorkspaceGitDiff {
        diff: String,
        truncated: bool,
        #[serde(default)]
        source: GitDiffSource,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(test, ts(as = "Option<bool>", optional))]
        has_unstaged: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(test, ts(as = "Option<bool>", optional))]
        has_staged: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        commit: Option<GitDiffCommitRef>,
    },
    WorkspaceGitCommit(GitCommitDetail),
    WorkspaceGitBranchDiff(GitBranchDiff),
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
        #[cfg_attr(test, ts(type = "number"))]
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
    WebControl(WebControlState),
}
