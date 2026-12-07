//! 工作区抽象接口（7 大交接点之一）。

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
