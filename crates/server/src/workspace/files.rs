//! 本机目录选择与工作区只读文件浏览、预览及搜索（放开非敏感外部软链浏览，严格拦截敏感凭据）。

use std::path::{Component, Path, PathBuf};

use mesh_protocol::{DirEntryInfo, FileChunk, FileContent, FileEntry, FileSearchMatch};

use crate::workspace::external_files;
use crate::workspace::files_git;
use crate::workspace::traits::{DirListing, WorkspaceError};

use super::file_content::{read_file_chunk, read_file_content};
use super::file_search;

#[cfg(test)]
use file_search::{MAX_SEARCH_FILE_BYTES, MAX_SEARCH_MATCHES};

/// 本机文件系统实现。
#[derive(Debug, Clone)]
pub struct LocalFileSystem {
    data_dir: PathBuf,
}

impl LocalFileSystem {
    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// 将路径规范化为以 `/` 分隔的相对路径字符串。
pub(super) fn to_slash_path(path: &Path) -> Option<String> {
    path.to_str()?;
    Some(
        path.components()
            .filter_map(|c| match c {
                Component::Normal(os) => os.to_str(),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/"),
    )
}

/// 校验工作区相对路径安全性：仅拒绝空路径、NUL 字节及越界/绝对路径段（`..`、根路径、盘符前缀）。
pub fn ensure_safe_rel_path(path: &str) -> Result<&str, WorkspaceError> {
    if path.is_empty() || path.contains('\0') {
        return Err(WorkspaceError::InvalidPath(format!(
            "无效的文件路径: {path}"
        )));
    }
    for comp in Path::new(path).components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(WorkspaceError::InvalidPath(format!(
                "禁止越界访问路径: {path}"
            )));
        }
    }
    Ok(path)
}

async fn resolve_browse_path(
    root: &Path,
    rel_path: Option<&str>,
    data_dir: &Path,
) -> Result<(PathBuf, PathBuf), WorkspaceError> {
    let canon_root = tokio::fs::canonicalize(root)
        .await
        .map_err(|err| WorkspaceError::NotFound(format!("{}: {err}", display_path(root))))?;
    let rel = rel_path.unwrap_or_default();
    if rel.starts_with('\\') || external_files::is_absolute_path_str(rel) {
        return Err(WorkspaceError::InvalidPath(
            "目录必须是工作区相对路径".into(),
        ));
    }
    if rel.is_empty() {
        return Ok((canon_root.clone(), canon_root));
    }
    let rel = ensure_safe_rel_path(rel)?;
    let candidate = canon_root.join(rel);
    let canon_target =
        tokio::fs::canonicalize(&candidate)
            .await
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => WorkspaceError::NotFound(rel.to_owned()),
                _ => WorkspaceError::Io(err.to_string()),
            })?;
    if !canon_target.starts_with(&canon_root) {
        let data = data_dir.to_owned();
        let target_check = canon_target.clone();
        let sensitive = tokio::task::spawn_blocking(move || {
            external_files::PathPolicy::new(&data).is_sensitive(&target_check)
        })
        .await
        .unwrap_or(true);
        if sensitive {
            return Err(WorkspaceError::FileAccessDenied(
                "受保护的敏感凭据路径".into(),
            ));
        }
    }
    Ok((canon_root, canon_target))
}

impl LocalFileSystem {
    /// 列出指定路径下的子目录（`path` 为空时默认用户主目录）。
    pub async fn list_dirs(&self, path: Option<&str>) -> Result<DirListing, WorkspaceError> {
        let raw = match path.filter(|s| !s.is_empty()) {
            Some(value) if value == "~" || value.starts_with("~/") || value.starts_with("~\\") => {
                external_files::expand_tilde_path(value)?
            }
            Some(value) => PathBuf::from(value),
            None => external_files::home_dir()?,
        };
        let current = tokio::fs::canonicalize(&raw)
            .await
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => WorkspaceError::NotFound(display_path(&raw)),
                std::io::ErrorKind::PermissionDenied => {
                    WorkspaceError::InvalidPath(format!("无权访问路径: {}", display_path(&raw)))
                }
                _ => WorkspaceError::Io(err.to_string()),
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

        if current.to_str().is_none() {
            return Err(WorkspaceError::InvalidPath("目录路径不是 UTF-8".into()));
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
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let child = entry.path();
            let Ok(child_meta) = tokio::fs::metadata(&child).await else {
                continue;
            };
            if !child_meta.is_dir() {
                continue;
            }
            entries.push(DirEntryInfo {
                name,
                path: display_path(&child),
            });
        }
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(DirListing {
            current: display_path(&current),
            parent: current.parent().map(display_path),
            entries,
        })
    }

    /// 列出项目根目录下指定子目录的文件与子文件夹（支持浏览指向非敏感外部目录的软链，防循环递归）。
    pub async fn list_files(
        &self,
        root: &Path,
        rel_path: Option<&str>,
    ) -> Result<Vec<FileEntry>, WorkspaceError> {
        let (canon_root, target) = resolve_browse_path(root, rel_path, &self.data_dir).await?;
        let meta = tokio::fs::metadata(&target)
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))?;
        if !meta.is_dir() {
            return Err(WorkspaceError::InvalidPath("目标不是目录".into()));
        }
        let policy = {
            let data = self.data_dir.clone();
            tokio::task::spawn_blocking(move || external_files::PathPolicy::new(&data))
                .await
                .map_err(|err| WorkspaceError::Io(err.to_string()))?
        };
        let mut reader = tokio::fs::read_dir(&target)
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))?;
        let mut entries = Vec::new();
        while let Some(entry) = reader
            .next_entry()
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))?
        {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name == ".git" {
                continue;
            }
            let child = entry.path();
            let Ok(sym_meta) = tokio::fs::symlink_metadata(&child).await else {
                continue;
            };
            let child_meta = if sym_meta.file_type().is_symlink() {
                let Ok(real) = tokio::fs::canonicalize(&child).await else {
                    continue;
                };
                // 指向项目外的敏感凭据/私密目录软链一律隐藏；普通外部软链（如共享技能/脚本目录）允许展开。
                if !real.starts_with(&canon_root) && policy.is_sensitive(&real) {
                    continue;
                }
                let Ok(meta) = tokio::fs::metadata(&real).await else {
                    continue;
                };
                // 跳过指向当前目录或任一祖先目录的软链（如 `a/back -> ..`、`sub/self -> .`），防止前端目录树递归死循环。
                if meta.is_dir() && target.starts_with(&real) {
                    continue;
                }
                meta
            } else {
                sym_meta
            };
            // 展示路径保留用户访问的软链别名，实际读取和越界检查使用规范路径。
            let logical = Path::new(rel_path.unwrap_or_default()).join(&name);
            let Some(rel) = to_slash_path(&logical) else {
                continue;
            };
            entries.push(FileEntry {
                name,
                path: rel,
                is_dir: child_meta.is_dir(),
                size: if child_meta.is_dir() {
                    0
                } else {
                    child_meta.len()
                },
                git_status: None,
                git_ignored: false,
                git_staged: false,
                git_path: None,
            });
        }
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        files_git::annotate_entries(&canon_root, &target, &self.data_dir, entries).await
    }

    /// 预览已通过鉴权的规范化路径（自动截断大文本，图片与 PDF 按预览上限返回）。
    pub async fn read_external_file(&self, abs_path: &Path) -> Result<FileContent, WorkspaceError> {
        let shown = abs_path
            .to_str()
            .ok_or_else(|| WorkspaceError::InvalidPath("文件路径不是 UTF-8".into()))?
            .replace('\\', "/");
        read_file_content(abs_path, shown).await
    }

    /// 为工作区内已读取的文件预览补充实时 Git 状态（非 Git 目录或工作区外文件静默跳过）。
    pub async fn annotate_file_git_status(
        &self,
        canon_root: &Path,
        canon_file: &Path,
        file: &mut FileContent,
    ) {
        files_git::annotate_file_content(canon_root, canon_file, &self.data_dir, file).await;
    }

    /// 分片读取已鉴权的规范化文件，检查下载期间文件版本是否发生变化。
    pub async fn read_file_chunk(
        &self,
        path: &Path,
        offset: u64,
        revision: Option<&str>,
    ) -> Result<FileChunk, WorkspaceError> {
        read_file_chunk(path, offset, revision).await
    }

    /// 在项目根目录内统一搜索（文件名优先并兼顾文本内容，自动跳过 `.git`/`node_modules`/`target`）。
    pub async fn search_files(
        &self,
        root: &Path,
        query: &str,
    ) -> Result<Vec<FileSearchMatch>, WorkspaceError> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Ok(Vec::new());
        }
        let (canon_root, _) = resolve_browse_path(root, None, &self.data_dir).await?;
        let data_dir = self.data_dir.clone();
        file_search::search_workspace(canon_root, data_dir, needle)
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))
    }
}

#[cfg(test)]
#[path = "files_tests.rs"]
mod tests;
