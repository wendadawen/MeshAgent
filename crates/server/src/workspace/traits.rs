//! 工作区抽象接口（7 大交接点之一）。

use std::path::Path;

use async_trait::async_trait;
use mesh_protocol::{
    DirEntryInfo, FileChunk, FileContent, FileEntry, FileSearchMatch, GitBranchDiff, GitBranchInfo,
    GitCommitDetail, GitCommitInfo, GitStatusFile, WorktreeInfo,
};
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

    /// 预览已通过鉴权的规范化路径（自动截断大文本，图片与 PDF 按预览上限返回）。
    async fn read_external_file(&self, abs_path: &Path) -> Result<FileContent, WorkspaceError>;

    /// 分片读取已鉴权的规范化文件，检查下载期间文件版本是否发生变化。
    async fn read_file_chunk(
        &self,
        path: &Path,
        offset: u64,
        revision: Option<&str>,
    ) -> Result<FileChunk, WorkspaceError>;

    /// 在项目根目录内统一搜索（文件名优先并兼顾文本内容，自动跳过 `.git`/`node_modules`/`target`）。
    async fn search_files(
        &self,
        root: &Path,
        query: &str,
    ) -> Result<Vec<FileSearchMatch>, WorkspaceError>;
}

/// 本机 Git 只读查询抽象（分支与提交图、差异与提交详情，与对话内核解耦）。
#[async_trait]
pub trait GitOps: Send + Sync {
    /// 读取工作区所在 Git 仓库的分支列表（含远程）、未提交文件列表与拓扑提交图（支持按分支与关键词筛选）。
    async fn git_graph(
        &self,
        dir: &Path,
        limit: u32,
        branch: Option<&str>,
        search: Option<&str>,
    ) -> Result<GitGraphData, WorkspaceError>;

    /// 路径与状态列表一致，相对于仓库根。仅未跟踪文件生成新增预览，受保护路径返回 FileAccessDenied。
    async fn git_diff(
        &self,
        dir: &Path,
        path: Option<&str>,
        staged: bool,
        ignore_whitespace: bool,
    ) -> Result<(String, bool), WorkspaceError>;

    /// 读取单次提交的改动文件列表与有界 diff 原文（传入 `path` 时仅按该单文件拉取 diff）。
    async fn git_commit_detail(
        &self,
        dir: &Path,
        sha: &str,
        path: Option<&str>,
        ignore_whitespace: bool,
    ) -> Result<GitCommitDetail, WorkspaceError>;

    /// 读取当前分支相对默认/指定基线分支（`merge-base...HEAD`）的总改动文件清单与有界 diff。
    async fn git_branch_diff(
        &self,
        dir: &Path,
        base_ref: Option<&str>,
        path: Option<&str>,
        ignore_whitespace: bool,
    ) -> Result<GitBranchDiff, WorkspaceError>;

    /// 列出当前仓库关联的全部 Git Worktree。
    async fn list_worktrees(
        &self,
        dir: &Path,
        active_session_cwds: &[String],
    ) -> Result<Vec<WorktreeInfo>, WorkspaceError>;

    /// 在受管目录按需创建隔离 Git Worktree。
    async fn create_worktree(
        &self,
        dir: &Path,
        branch_name: Option<&str>,
        base_ref: Option<&str>,
    ) -> Result<WorktreeInfo, WorkspaceError>;

    /// 安全删除指定受管 Worktree（拒删脏工作树、主工作树、非受管目录与被会话引用的工作树）。
    async fn remove_worktree(
        &self,
        dir: &Path,
        path: &str,
        active_session_cwds: &[String],
    ) -> Result<(bool, Option<String>), WorkspaceError>;

    /// 清理无未提交改动且无活跃会话引用的孤儿托管 Worktree。
    async fn prune_worktrees(
        &self,
        dir: &Path,
        active_session_cwds: &[String],
    ) -> Result<(Vec<String>, Vec<String>), WorkspaceError>;
}
