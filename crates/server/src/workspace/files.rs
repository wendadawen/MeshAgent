//! 本机目录与文件访问实现（占位骨架，由服务端核心子代理完整落地）。

use std::path::Path;

use async_trait::async_trait;

use crate::workspace::traits::{DirListing, FileSystem, WorkspaceError};

/// 本机文件系统实现。
#[derive(Debug, Default, Clone)]
pub struct LocalFileSystem;

impl LocalFileSystem {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl FileSystem for LocalFileSystem {
    async fn list_dirs(&self, _path: Option<&str>) -> Result<DirListing, WorkspaceError> {
        Err(WorkspaceError::Unsupported("目录选择尚未实现".into()))
    }

    async fn read_file(&self, _path: &Path, _max_bytes: usize) -> Result<String, WorkspaceError> {
        Err(WorkspaceError::Unsupported("文件读取尚未实现".into()))
    }
}
