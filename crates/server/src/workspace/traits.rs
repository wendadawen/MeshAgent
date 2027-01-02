//! 工作区数据结构与统一错误类型。

use mesh_protocol::{
    DirEntryInfo, GitBranchInfo, GitCommitInfo, GitDiffCommitRef, GitDiffScope, GitDiffSource,
    GitStatusFile,
};
use thiserror::Error;

/// 工作区操作错误。
#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("目录或文件不存在: {0}")]
    NotFound(String),
    #[error("任务不存在: {0}")]
    TaskNotFound(String),
    #[error("路径无效或无权访问: {0}")]
    InvalidPath(String),
    #[error("禁止访问文件: {0}")]
    FileAccessDenied(String),
    #[error("文件系统操作失败: {0}")]
    Io(String),
    #[error("Git 操作失败: {0}")]
    Git(String),
    #[error("网页连接失败: {0}")]
    BrowserConnection(String),
}

/// 目录列表返回结果。
#[derive(Debug, Clone)]
pub struct DirListing {
    pub next: Option<String>,
    pub current: String,
    pub parent: Option<String>,
    pub entries: Vec<DirEntryInfo>,
}

/// 工作区 Git 提交图汇总数据（含本地/远程分支、子目录前缀、未提交文件列表、脏祖先目录与拓扑提交图）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitGraphData {
    pub current_branch: Option<String>,
    pub repo_prefix: Option<String>,
    pub dirty_files: Vec<GitStatusFile>,
    pub dirty_dirs: Vec<String>,
    pub detached_sha: Option<String>,
    pub branches: Vec<GitBranchInfo>,
    pub commits: Vec<GitCommitInfo>,
    pub total_commits: u32,
}

/// 工作区或提交区间 Diff 查询参数。
#[derive(Debug, Clone, Default)]
pub struct GitDiffQuery<'a> {
    pub path: Option<&'a str>,
    pub scope: GitDiffScope,
    pub path_in_repo: bool,
    pub base_sha: Option<&'a str>,
    pub head_sha: Option<&'a str>,
}

/// 工作区或提交区间 Diff 查询结果（含命中来源、双侧脏标记与关联提交摘要）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GitDiffResult {
    pub diff: String,
    pub truncated: bool,
    pub source: GitDiffSource,
    pub has_unstaged: bool,
    pub has_staged: bool,
    pub commit: Option<GitDiffCommitRef>,
}
