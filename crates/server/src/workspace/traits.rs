//! 工作区抽象接口（7 大交接点之一）。

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use mesh_protocol::{
    DirEntryInfo, FileChunk, FileContent, FileEntry, FileSearchMatch, GitBranchInfo,
    GitCommitDetail, GitCommitInfo, GitStatusFile,
};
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

/// 工作区 Git 提交图汇总数据（含本地/远程分支、未提交文件列表与拓扑提交图）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitGraphData {
    pub current_branch: Option<String>,
    pub dirty_count: u32,
    pub dirty_files: Vec<GitStatusFile>,
    pub branches: Vec<GitBranchInfo>,
    pub commits: Vec<GitCommitInfo>,
}

/// 本机目录与项目只读文件访问抽象。
#[async_trait]
pub trait FileSystem: Send + Sync {
    /// 列出指定路径下的子目录（`path` 为空时默认用户主目录）。
    async fn list_dirs(&self, path: Option<&str>) -> Result<DirListing, WorkspaceError>;

    /// 列出项目根目录下指定子目录的文件与子文件夹（严格禁越界）。
    async fn list_files(
        &self,
        root: &Path,
        rel_path: Option<&str>,
    ) -> Result<Vec<FileEntry>, WorkspaceError>;

    /// 只读读取项目根目录内的指定文件（大文件自动截断，二进制文件安全标记）。
    async fn read_file(&self, root: &Path, rel_path: &str) -> Result<FileContent, WorkspaceError>;

    /// 预览已通过鉴权的规范化路径（与 `read_file` 共享大小限制与预览格式规则）。
    async fn read_external_file(&self, abs_path: &Path) -> Result<FileContent, WorkspaceError>;

    /// 分片读取已鉴权的规范化文件，检查下载期间文件版本是否发生变化。
    async fn read_file_chunk(
        &self,
        path: &Path,
        offset: u64,
        revision: Option<&str>,
    ) -> Result<FileChunk, WorkspaceError>;

    /// 在项目根目录内按文件名或文本内容搜索（自动跳过 `.git`/`node_modules`/`target`）。
    async fn search_files(
        &self,
        root: &Path,
        query: &str,
        search_content: bool,
    ) -> Result<Vec<FileSearchMatch>, WorkspaceError>;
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

/// 本机 Git 操作抽象（隔离 worktree 与第 5 期提交图查询，与对话内核解耦）。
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

    /// 读取工作区所在 Git 仓库的分支列表（含远程）、未提交文件列表与拓扑提交图（支持按分支与关键词筛选）。
    async fn git_graph(
        &self,
        dir: &Path,
        limit: u32,
        branch: Option<&str>,
        search: Option<&str>,
    ) -> Result<GitGraphData, WorkspaceError>;

    /// 读取工作区未提交改动的有界 diff 原文。
    async fn git_diff(
        &self,
        dir: &Path,
        path: Option<&str>,
        staged: bool,
    ) -> Result<(String, bool), WorkspaceError>;

    /// 读取单次提交的改动文件列表与有界 diff 原文。
    async fn git_commit_detail(
        &self,
        dir: &Path,
        sha: &str,
    ) -> Result<GitCommitDetail, WorkspaceError>;
}
