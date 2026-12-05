//! 工作区抽象接口（7 大交接点之一）。
//!
//! 职责分为 3 个独立子接口：
//! - `FileSystem`：目录选择（1 期）与文件浏览/搜索/预览（5 期）；
//! - `GitOps`：隔离 worktree 创建合并（4 期）与 Git 记录/改动对比（5 期）；
//! - `TerminalHost`：远程终端 PTY（5 期）。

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
    #[error("当前功能尚未实现: {0}")]
    Unsupported(String),
}

/// 目录列表返回结果。
#[derive(Debug, Clone)]
pub struct DirListing {
    pub current: String,
    pub parent: Option<String>,
    pub entries: Vec<DirEntryInfo>,
}

/// 隔离 Git worktree 句柄（供第 4 期总控隔离小弟改代码使用）。
#[derive(Debug, Clone)]
pub struct WorktreeHandle {
    pub branch: String,
    pub path: PathBuf,
}

/// 本机目录与文件访问抽象。
#[async_trait]
pub trait FileSystem: Send + Sync {
    /// 列出指定路径下的子目录（`path` 为空时默认用户主目录）。
    async fn list_dirs(&self, path: Option<&str>) -> Result<DirListing, WorkspaceError>;
    /// 读取单个文本文件内容（受大小上限保护，第 5 期启用）。
    async fn read_file(&self, path: &Path, max_bytes: usize) -> Result<String, WorkspaceError>;
}

/// Git 工作副本与提交记录抽象（第 4 期实现 worktree，第 5 期补齐提交与改动查询）。
#[async_trait]
pub trait GitOps: Send + Sync {
    async fn create_worktree(
        &self,
        repo_root: &Path,
        name: &str,
    ) -> Result<WorktreeHandle, WorkspaceError>;
    async fn diff_worktree(&self, worktree_path: &Path) -> Result<String, WorkspaceError>;
    async fn merge_worktree(
        &self,
        repo_root: &Path,
        handle: &WorktreeHandle,
    ) -> Result<(), WorkspaceError>;
    async fn remove_worktree(
        &self,
        repo_root: &Path,
        handle: &WorktreeHandle,
    ) -> Result<(), WorkspaceError>;
}

/// 远程终端 PTY 抽象（第 5 期落地）。
#[async_trait]
pub trait TerminalHost: Send + Sync {
    async fn spawn(&self, cwd: &Path, cols: u16, rows: u16) -> Result<String, WorkspaceError>;
    async fn write(&self, term_id: &str, data: &[u8]) -> Result<(), WorkspaceError>;
    async fn resize(&self, term_id: &str, cols: u16, rows: u16) -> Result<(), WorkspaceError>;
    async fn kill(&self, term_id: &str) -> Result<(), WorkspaceError>;
}
