//! Hub 向 Link 返回的强类型响应载荷（Reply）。

use std::fmt;

use serde::{Deserialize, Serialize};
#[cfg(test)]
use ts_rs::TS;

use crate::collab::CollabChild;
use crate::event::EventEnvelope;
use crate::model::{
    ApprovalRequest, DirEntryInfo, ExternalMcpServer, HubSettings, HubStorageCleanupResult,
    HubStorageStats, LinkInfo, ProviderInfo, ProviderQuota, QuestionRequest, QueuedMessage,
    Session, SessionProcessInfo, SessionSearchHit, SessionStats,
};
use crate::workspace::{
    BgTaskInfo, FileChunk, FileContent, FileEntry, FileLines, FileSearchMatch, GitBranchInfo,
    GitCommitDetail, GitCommitInfo, GitCompare, GitDiffCommitRef, GitDiffSource, GitStatusFile,
    RemoteBrowserSnapshot, SessionProcessEntry,
};

/// 对应指令的强类型返回载荷。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    Ok,
    /// 焦点与正文过滤已生效；不晚于 `seq` 的事件仍按旧过滤发出，可能缺少正文。
    Focused {
        #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
        #[cfg_attr(test, ts(type = "number"))]
        seq: u64,
    },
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        next: Option<String>,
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
        /// 有阻塞审批或提问的会话及其所属轮次，在读取请求的同一锁内采集。
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        active_turns: Option<std::collections::HashMap<String, String>>,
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
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        has_more: bool,
        queue: Vec<QueuedMessage>,
        /// 排队队列当前是否处于搁置态（需用户点击继续或发新消息解除）。
        #[serde(
            default,
            skip_serializing_if = "std::ops::Not::not",
            deserialize_with = "crate::serde_util::null_as_default"
        )]
        #[cfg_attr(test, ts(as = "Option<bool>", optional))]
        queue_held: bool,
        pending_approvals: Vec<ApprovalRequest>,
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        pending_questions: Vec<QuestionRequest>,
        /// 会话权威全量统计与上下文变化曲线（仅首次加载最新页时下发，向前翻页为空）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        stats: Option<SessionStats>,
        /// 顶层会话的协作子会话及轮次状态快照（仅顶层最新页有效；空数组也显式下发，以便客户端清空旧协作缓存与脏标记）。
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        #[cfg_attr(test, ts(as = "Option<Vec<CollabChild>>", optional))]
        collab: Vec<CollabChild>,
    },
    /// 单轮协作的只读受限事件快照分页结果。
    CollabTurnEvents {
        events: Vec<EventEnvelope>,
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        has_more: bool,
    },
    MessageAccepted {
        queued: bool,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        next: Option<String>,
        entries: Vec<FileEntry>,
    },
    WorkspaceFile(FileContent),
    FileChunk(FileChunk),
    FileLines(FileLines),
    WorkspaceSearch {
        matches: Vec<FileSearchMatch>,
        truncated: bool,
    },
    WorkspaceGitGraph {
        current_branch: Option<String>,
        /// 会话工作目录相对 Git 仓库根目录的前缀（仅会话位于子目录时下发，供 Git 页精确映射打开文件路径）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        repo_prefix: Option<String>,
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        dirty_files: Vec<GitStatusFile>,
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "crate::serde_util::null_as_default"
        )]
        #[cfg_attr(test, ts(as = "Option<Vec<String>>", optional))]
        dirty_dirs: Vec<String>,
        /// 分离 HEAD 时当前提交的短哈希。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        detached_sha: Option<String>,
        branches: Vec<GitBranchInfo>,
        commits: Vec<GitCommitInfo>,
        /// 所看范围的提交总数，不受条数上限与搜索影响。
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        total_commits: u32,
    },
    WorkspaceGitDiff {
        diff: String,
        truncated: bool,
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        source: GitDiffSource,
        #[serde(
            default,
            skip_serializing_if = "std::ops::Not::not",
            deserialize_with = "crate::serde_util::null_as_default"
        )]
        #[cfg_attr(test, ts(as = "Option<bool>", optional))]
        has_unstaged: bool,
        #[serde(
            default,
            skip_serializing_if = "std::ops::Not::not",
            deserialize_with = "crate::serde_util::null_as_default"
        )]
        #[cfg_attr(test, ts(as = "Option<bool>", optional))]
        has_staged: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        commit: Option<GitDiffCommitRef>,
    },
    WorkspaceGitCommit(GitCommitDetail),
    WorkspaceGitCompare(GitCompare),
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
        #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
        #[cfg_attr(test, ts(type = "number"))]
        size_bytes: u64,
    },
    HubStorage(HubStorageStats),
    HubStorageCleanup(HubStorageCleanupResult),
    WebRemoteSnapshot(RemoteBrowserSnapshot),
}

macro_rules! fmt_reply_struct {
    ($f:expr, $name:literal $(, $field:ident)* $(,)?) => {{
        let mut s = $f.debug_struct($name);
        $(s.field(stringify!($field), $field);)*
        s.finish()
    }};
}

impl fmt::Debug for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ok => f.write_str("Ok"),
            Self::Focused { seq } => fmt_reply_struct!(f, "Focused", seq),
            Self::HubSettings(v) => f.debug_tuple("HubSettings").field(v).finish(),
            Self::PairingCode {
                code: _,
                expires_at,
            } => f
                .debug_struct("PairingCode")
                .field("code", &"[REDACTED]")
                .field("expires_at", expires_at)
                .finish(),
            Self::Paired { token: _ } => f
                .debug_struct("Paired")
                .field("token", &"[REDACTED]")
                .finish(),
            Self::Links { links } => fmt_reply_struct!(f, "Links", links),
            Self::Link(v) => f.debug_tuple("Link").field(v).finish(),
            Self::Providers { providers } => fmt_reply_struct!(f, "Providers", providers),
            Self::Quotas { quotas } => fmt_reply_struct!(f, "Quotas", quotas),
            Self::Dirs {
                next: _,
                current,
                parent,
                entries,
                selection_error,
            } => fmt_reply_struct!(f, "Dirs", current, parent, entries, selection_error),
            Self::Sessions { sessions } => fmt_reply_struct!(f, "Sessions", sessions),
            Self::SearchSessions { hits } => fmt_reply_struct!(f, "SearchSessions", hits),
            Self::Session(v) => f.debug_tuple("Session").field(v).finish(),
            Self::Pending {
                approvals,
                questions,
                active_turns,
            } => fmt_reply_struct!(f, "Pending", approvals, questions, active_turns),
            Self::CollabSnapshot { collab } => fmt_reply_struct!(f, "CollabSnapshot", collab),
            Self::SessionHistoryPage { events, has_more } => {
                fmt_reply_struct!(f, "SessionHistoryPage", events, has_more)
            }
            Self::SessionDetail {
                session,
                events,
                has_more,
                queue,
                queue_held,
                pending_approvals,
                pending_questions,
                stats,
                collab,
            } => fmt_reply_struct!(
                f,
                "SessionDetail",
                session,
                events,
                has_more,
                queue,
                queue_held,
                pending_approvals,
                pending_questions,
                stats,
                collab
            ),
            Self::CollabTurnEvents { events, has_more } => {
                fmt_reply_struct!(f, "CollabTurnEvents", events, has_more)
            }
            Self::MessageAccepted { queued } => {
                fmt_reply_struct!(f, "MessageAccepted", queued)
            }
            Self::QueuedMessage { message } => fmt_reply_struct!(f, "QueuedMessage", message),
            Self::Processes { processes } => fmt_reply_struct!(f, "Processes", processes),
            Self::ExternalMcps { servers } => fmt_reply_struct!(f, "ExternalMcps", servers),
            Self::WorkspaceFiles { entries, .. } => fmt_reply_struct!(f, "WorkspaceFiles", entries),
            Self::WorkspaceFile(v) => f.debug_tuple("WorkspaceFile").field(v).finish(),
            Self::FileChunk(v) => f.debug_tuple("FileChunk").field(v).finish(),
            Self::FileLines(v) => f
                .debug_struct("FileLines")
                .field("start", &v.start)
                .field("total", &v.total)
                .finish_non_exhaustive(),
            Self::WorkspaceSearch { matches, truncated } => {
                fmt_reply_struct!(f, "WorkspaceSearch", matches, truncated)
            }
            Self::WorkspaceGitGraph {
                current_branch,
                repo_prefix,
                dirty_files,
                dirty_dirs,
                detached_sha,
                branches,
                commits,
                total_commits,
            } => fmt_reply_struct!(
                f,
                "WorkspaceGitGraph",
                current_branch,
                repo_prefix,
                dirty_files,
                dirty_dirs,
                detached_sha,
                branches,
                commits,
                total_commits
            ),
            Self::WorkspaceGitDiff {
                diff,
                truncated,
                source,
                has_unstaged,
                has_staged,
                commit,
            } => fmt_reply_struct!(
                f,
                "WorkspaceGitDiff",
                diff,
                truncated,
                source,
                has_unstaged,
                has_staged,
                commit
            ),
            Self::WorkspaceGitCommit(v) => f.debug_tuple("WorkspaceGitCommit").field(v).finish(),
            Self::WorkspaceGitCompare(v) => f.debug_tuple("WorkspaceGitCompare").field(v).finish(),
            Self::SessionProcessTree { processes } => {
                fmt_reply_struct!(f, "SessionProcessTree", processes)
            }
            Self::BgTasks { tasks } => fmt_reply_struct!(f, "BgTasks", tasks),
            Self::BgTaskLog {
                task_id,
                log,
                truncated,
            } => fmt_reply_struct!(f, "BgTaskLog", task_id, log, truncated),
            Self::ServerLog {
                path,
                content,
                truncated,
                size_bytes,
            } => fmt_reply_struct!(f, "ServerLog", path, content, truncated, size_bytes),
            Self::HubStorage(v) => f.debug_tuple("HubStorage").field(v).finish(),
            Self::HubStorageCleanup(v) => f.debug_tuple("HubStorageCleanup").field(v).finish(),
            Self::WebRemoteSnapshot(v) => f.debug_tuple("WebRemoteSnapshot").field(v).finish(),
        }
    }
}
