//! 工作区抽象接口（7 大交接点之一）。

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use mesh_protocol::DirEntryInfo;
use thiserror::Error;

/// 工作区操作错误。
#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("目录或文件不存在: {0}")]
    NotFound(String),
    #[error("路径无效或无权访问: {0}")]
    InvalidPath(String),
    #[error("文件系统操作失败: {0}")]
    Io(String),
    #[error("Git 操作失败: {0}")]
    Git(String),
}

/// 目录列表返回结果。
#[derive(Debug, Clone)]
pub struct DirListing {
    pub current: String,
    pub parent: Option<String>,
    pub entries: Vec<DirEntryInfo>,
}

/// 本机目录访问抽象。
#[async_trait]
pub trait FileSystem: Send + Sync {
    /// 列出指定路径下的子目录（`path` 为空时默认用户主目录）。
    async fn list_dirs(&self, path: Option<&str>) -> Result<DirListing, WorkspaceError>;
}

/// 子会话隔离 Git worktree 创建结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeHandle {
    pub repo_root: PathBuf,
    pub worktree_dir: PathBuf,
    pub branch: String,
    pub base_branch: String,
}

/// 子会话隔离 worktree 改动摘要（供父会话决策合并还是丢弃）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeSummary {
    pub branch: String,
    pub base_branch: String,
    pub dirty_files: Vec<String>,
    pub commits_ahead: u32,
    pub diff_stat: String,
}

/// 本机 Git worktree 隔离与合并抽象（与对话内核解耦）。
#[async_trait]
pub trait GitOps: Send + Sync {
    /// 判断目录是否位于 Git 仓库内；若是返回仓库根目录，否则返回 `None`。
    async fn repo_root(&self, dir: &Path) -> Result<Option<PathBuf>, WorkspaceError>;

    /// 在 `worktree_dir` 为子会话创建独立分支 `branch` 的隔离 worktree。
    async fn create_worktree(
        &self,
        repo_root: &Path,
        worktree_dir: &Path,
        branch: &str,
    ) -> Result<WorktreeHandle, WorkspaceError>;

    /// 汇总子会话 worktree 相对父分支的提交数、未提交文件与 diff 统计。
    async fn summarize_worktree(
        &self,
        repo_root: &Path,
        worktree_dir: &Path,
        branch: &str,
    ) -> Result<WorktreeSummary, WorkspaceError>;

    /// 将子会话 worktree 的改动（如有未提交改动先自动提交至子分支）安全合并回基准分支，并移除 worktree 目录与分支。
    async fn merge_worktree(
        &self,
        repo_root: &Path,
        worktree_dir: &Path,
        branch: &str,
        expected_base_branch: Option<&str>,
        commit_message: &str,
    ) -> Result<String, WorkspaceError>;

    /// 清理 worktree 目录；`delete_branch = false` 保留未合并分支（归档联动），`true` 同时删分支（丢弃）。
    async fn remove_worktree(
        &self,
        repo_root: &Path,
        worktree_dir: &Path,
        branch: &str,
        delete_branch: bool,
    ) -> Result<(), WorkspaceError>;
}
