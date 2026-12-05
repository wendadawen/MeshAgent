//! 本机目录选择与受限文本读取。

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use mesh_protocol::DirEntryInfo;

use crate::workspace::traits::{DirListing, FileSystem, WorkspaceError};

/// 本机文件系统实现。
#[derive(Debug, Default, Clone)]
pub struct LocalFileSystem;

impl LocalFileSystem {
    pub fn new() -> Self {
        Self
    }
}

fn home_dir() -> Result<PathBuf, WorkspaceError> {
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return Ok(PathBuf::from(home));
    }
    if let Ok(home) = std::env::var("USERPROFILE")
        && !home.trim().is_empty()
    {
        return Ok(PathBuf::from(home));
    }
    Err(WorkspaceError::InvalidPath("无法确定用户主目录".into()))
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[async_trait]
impl FileSystem for LocalFileSystem {
    async fn list_dirs(&self, path: Option<&str>) -> Result<DirListing, WorkspaceError> {
        let raw = match path {
            Some(value) if !value.trim().is_empty() => PathBuf::from(value),
            _ => home_dir()?,
        };
        let current = tokio::fs::canonicalize(&raw).await.map_err(|_| {
            WorkspaceError::InvalidPath(format!("目录不存在: {}", display_path(&raw)))
        })?;
        let meta = tokio::fs::metadata(&current)
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))?;
        if !meta.is_dir() {
            return Err(WorkspaceError::InvalidPath(format!(
                "路径不是目录: {}",
                display_path(&current)
            )));
        }

        let mut reader = tokio::fs::read_dir(&current)
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))?;
        let mut entries = Vec::new();
        loop {
            let next = reader
                .next_entry()
                .await
                .map_err(|err| WorkspaceError::Io(err.to_string()))?;
            let Some(entry) = next else {
                break;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let child = current.join(&name);
            let Ok(child_meta) = tokio::fs::metadata(&child).await else {
                continue;
            };
            if !child_meta.is_dir() {
                continue;
            }
            entries.push(DirEntryInfo {
                name,
                path: display_path(&child),
                is_dir: true,
            });
        }
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(DirListing {
            current: display_path(&current),
            parent: current.parent().map(display_path),
            entries,
        })
    }

    async fn read_file(&self, path: &Path, max_bytes: usize) -> Result<String, WorkspaceError> {
        let meta = tokio::fs::metadata(path).await.map_err(|_| {
            WorkspaceError::InvalidPath(format!("文件不存在: {}", display_path(path)))
        })?;
        if !meta.is_file() {
            return Err(WorkspaceError::InvalidPath(format!(
                "路径不是文件: {}",
                display_path(path)
            )));
        }
        let len = usize::try_from(meta.len())
            .map_err(|_| WorkspaceError::InvalidPath("文件超过大小限制".into()))?;
        if len > max_bytes {
            return Err(WorkspaceError::InvalidPath(format!(
                "文件超过大小限制 {max_bytes} 字节"
            )));
        }
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))?;
        String::from_utf8(bytes).map_err(|_| WorkspaceError::Io("文件不是 UTF-8 文本".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lists_dirs_and_limits_reads() -> Result<(), String> {
        let root = std::env::temp_dir().join(format!("mesh-fs-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(root.join("b"))
            .await
            .map_err(|err| err.to_string())?;
        tokio::fs::create_dir_all(root.join("a"))
            .await
            .map_err(|err| err.to_string())?;
        tokio::fs::create_dir_all(root.join(".hidden"))
            .await
            .map_err(|err| err.to_string())?;
        tokio::fs::write(root.join("note.txt"), "hello")
            .await
            .map_err(|err| err.to_string())?;

        let fs = LocalFileSystem::new();
        let root_text = root.to_str().ok_or("临时目录路径不是 UTF-8")?;
        let listing = fs
            .list_dirs(Some(root_text))
            .await
            .map_err(|err| err.to_string())?;
        let canonical = tokio::fs::canonicalize(&root)
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(listing.current, canonical.to_string_lossy());
        assert_eq!(
            listing
                .entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert!(listing.entries.iter().all(|entry| entry.is_dir));
        assert!(listing.parent.is_some());

        let note = root.join("note.txt");
        let text = fs
            .read_file(&note, 5)
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(text, "hello");
        let too_big = fs.read_file(&note, 4).await;
        assert!(too_big.is_err());
        assert!(
            fs.list_dirs(Some(note.to_str().ok_or("路径编码失败")?))
                .await
                .is_err()
        );

        let _ = tokio::fs::remove_dir_all(&root).await;
        Ok(())
    }
}
