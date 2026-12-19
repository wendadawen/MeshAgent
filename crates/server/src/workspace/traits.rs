//! 工作区数据结构与统一错误类型。

use mesh_protocol::{DirEntryInfo, GitBranchInfo, GitCommitInfo, GitStatusFile};
use thiserror::Error;

/// 工作区操作错误。
#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("目录或文件不存在: {0}")]
    NotFound(String),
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
    pub current: String,
    pub parent: Option<String>,
    pub entries: Vec<DirEntryInfo>,
}

/// 工作区 Git 提交图汇总数据（含本地/远程分支、未提交文件列表、脏祖先目录、仓库根与拓扑提交图）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitGraphData {
    pub current_branch: Option<String>,
    pub dirty_files: Vec<GitStatusFile>,
    pub dirty_dirs: Vec<String>,
    pub repo_root: Option<String>,
    pub branches: Vec<GitBranchInfo>,
    pub commits: Vec<GitCommitInfo>,
}
