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
    external_files::strip_verbatim_prefix(&path.to_string_lossy())
}

/// 将路径规范化为以 `/` 分隔的相对路径字符串。
pub(crate) fn to_slash_path(path: &Path) -> Option<String> {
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

/// 单次目录列表返回的最大条目数（避免超大目录全量加载序列化并灌入 `git check-ignore --stdin`）。
const MAX_LIST_ENTRIES: usize = 2_000;

fn map_fs_io_err(err: std::io::Error) -> WorkspaceError {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        WorkspaceError::FileAccessDenied("系统无权访问该路径".into())
    } else {
        WorkspaceError::Io(err.to_string())
    }
}

/// 校验工作区相对路径安全性：跨平台拒绝空路径、NUL 字节、前导 `/` 或 `\`、Windows 盘符（含 `C:foo`）与 `..` 穿越段。
pub fn ensure_safe_rel_path(path: &str) -> Result<&str, WorkspaceError> {
    if path.is_empty() || path.contains('\0') {
        return Err(WorkspaceError::InvalidPath(format!(
            "无效的文件路径: {path}"
        )));
    }
    let bytes = path.as_bytes();
    if path.starts_with('/')
        || path.starts_with('\\')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || path.split(['/', '\\']).any(|seg| seg == "..")
    {
        return Err(WorkspaceError::InvalidPath(format!(
            "禁止越界访问路径: {path}"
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

/// 沿逻辑相对路径 `rel_hops` 逐跳解析并记录全部祖先规范化目录，无条件拦截敏感目录与多跳互指软链环。
async fn walk_rel_hops(
    canon_root: &Path,
    rel_hops: &str,
    err_path: &str,
    policy: &external_files::PathPolicy,
) -> Result<(PathBuf, Vec<PathBuf>), WorkspaceError> {
    let mut visited = vec![canon_root.to_path_buf()];
    let mut cur = canon_root.to_path_buf();
    for comp in Path::new(rel_hops).components() {
        let Component::Normal(seg) = comp else {
            continue;
        };
        let next = cur.join(seg);
        if policy.is_sensitive(&next) {
            return Err(WorkspaceError::FileAccessDenied(
                "受保护的敏感凭据路径".into(),
            ));
        }
        let canon_step = tokio::fs::canonicalize(&next)
            .await
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => WorkspaceError::NotFound(err_path.to_owned()),
                std::io::ErrorKind::PermissionDenied => {
                    WorkspaceError::FileAccessDenied("系统无权访问该路径".into())
                }
                _ => WorkspaceError::Io(err.to_string()),
            })?;
        if policy.is_sensitive(&canon_step) {
            return Err(WorkspaceError::FileAccessDenied(
                "受保护的敏感凭据路径".into(),
            ));
        }
        if tokio::fs::metadata(&canon_step)
            .await
            .is_ok_and(|m| m.is_dir())
        {
            if visited.iter().any(|anc| anc.starts_with(&canon_step)) {
                return Err(WorkspaceError::InvalidPath(format!(
                    "检测到目录软链循环: {err_path}"
                )));
            }
            visited.push(canon_step.clone());
        }
        cur = canon_step;
    }
    Ok((cur, visited))
}

/// 沿逻辑 `rel_path` 逐跳解析浏览目标目录，无条件校验 `PathPolicy` 敏感策略与目录软链环。
async fn resolve_browse_path_with_policy(
    root: &Path,
    rel_path: Option<&str>,
    policy: &external_files::PathPolicy,
) -> Result<(PathBuf, PathBuf, Vec<PathBuf>), WorkspaceError> {
    let canon_root = tokio::fs::canonicalize(root)
        .await
        .map_err(|err| WorkspaceError::NotFound(format!("{}: {err}", display_path(root))))?;
    if policy.is_sensitive(&canon_root) {
        return Err(WorkspaceError::FileAccessDenied(
            "受保护的敏感凭据路径".into(),
        ));
    }
    let rel = rel_path.unwrap_or_default();
    if rel.starts_with('\\') || external_files::is_absolute_path_str(rel) {
        return Err(WorkspaceError::InvalidPath(
            "目录必须是工作区相对路径".into(),
        ));
    }
    if rel.is_empty() {
        return Ok((canon_root.clone(), canon_root.clone(), vec![canon_root]));
    }
    let rel = ensure_safe_rel_path(rel)?;
    let (target, visited) = walk_rel_hops(&canon_root, rel, rel, policy).await?;
    Ok((canon_root, target, visited))
}

/// 校验工作区内相对文件路径的所有父目录跳点，拦截多跳互指目录软链环与受保护敏感目录。
pub(crate) async fn check_rel_file_ancestors(
    canon_root: &Path,
    rel: &str,
    policy: &external_files::PathPolicy,
) -> Result<(), WorkspaceError> {
    let rel = ensure_safe_rel_path(rel)?;
    if policy.is_sensitive(canon_root) {
        return Err(WorkspaceError::FileAccessDenied(
            "受保护的敏感凭据路径".into(),
        ));
    }
    let Some(parent_str) = Path::new(rel)
        .parent()
        .and_then(to_slash_path)
        .filter(|s| !s.is_empty())
    else {
        return Ok(());
    };
    let _ = walk_rel_hops(canon_root, &parent_str, rel, policy).await?;
    Ok(())
}

impl LocalFileSystem {
    async fn load_path_policy(&self) -> Result<external_files::PathPolicy, WorkspaceError> {
        let data = self.data_dir.clone();
        tokio::task::spawn_blocking(move || external_files::PathPolicy::new(&data))
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))
    }

    /// 列出指定路径下的子目录（`path` 为空时默认用户主目录），无条件拦截受保护敏感目录与软链。
    pub async fn list_dirs(&self, path: Option<&str>) -> Result<DirListing, WorkspaceError> {
        if path.is_some_and(|p| p.contains('\0')) {
            return Err(WorkspaceError::InvalidPath("目录路径包含非法空字符".into()));
        }
        let raw = match path.filter(|s| !s.is_empty()) {
            Some(value) if value == "~" || value.starts_with("~/") || value.starts_with("~\\") => {
                external_files::expand_tilde_path(value)?
            }
            Some(value) => PathBuf::from(value),
            None => external_files::home_dir()?,
        };
        let policy = self.load_path_policy().await?;
        if policy.is_sensitive(&raw) {
            return Err(WorkspaceError::FileAccessDenied(
                "受保护的敏感凭据路径".into(),
            ));
        }
        let current = tokio::fs::canonicalize(&raw)
            .await
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => WorkspaceError::NotFound(display_path(&raw)),
                std::io::ErrorKind::PermissionDenied => {
                    WorkspaceError::FileAccessDenied("系统无权访问该路径".into())
                }
                _ => WorkspaceError::Io(err.to_string()),
            })?;
        if policy.is_sensitive(&current) {
            return Err(WorkspaceError::FileAccessDenied(
                "受保护的敏感凭据路径".into(),
            ));
        }
        let meta = tokio::fs::metadata(&current).await.map_err(map_fs_io_err)?;
        if !meta.is_dir() {
            return Err(WorkspaceError::InvalidPath(format!(
                "路径不是目录: {}",
                display_path(&current)
            )));
        }

        if current.to_str().is_none() {
            return Err(WorkspaceError::InvalidPath("目录路径不是 UTF-8".into()));
        }
        let mut reader = tokio::fs::read_dir(&current).await.map_err(map_fs_io_err)?;
        let mut entries = Vec::new();
        loop {
            let next = reader.next_entry().await.map_err(map_fs_io_err)?;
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
            if policy.is_sensitive(&child) {
                continue;
            }
            let Ok(sym_meta) = tokio::fs::symlink_metadata(&child).await else {
                continue;
            };
            let is_dir = if sym_meta.file_type().is_symlink() {
                let Ok(real) = tokio::fs::canonicalize(&child).await else {
                    continue;
                };
                if policy.is_sensitive(&real) {
                    continue;
                }
                tokio::fs::metadata(&real)
                    .await
                    .is_ok_and(|meta| meta.is_dir())
            } else {
                sym_meta.is_dir()
            };
            if !is_dir {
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

    /// 列出项目根目录下指定子目录的文件与子文件夹（支持浏览指向非敏感外部目录的软链，防单跳与多跳循环递归）。
    pub async fn list_files(
        &self,
        root: &Path,
        rel_path: Option<&str>,
    ) -> Result<Vec<FileEntry>, WorkspaceError> {
        let policy = self.load_path_policy().await?;
        let (canon_root, target, visited_ancestors) =
            resolve_browse_path_with_policy(root, rel_path, &policy).await?;
        let meta = tokio::fs::metadata(&target).await.map_err(map_fs_io_err)?;
        if !meta.is_dir() {
            return Err(WorkspaceError::InvalidPath("目标不是目录".into()));
        }
        let mut reader = tokio::fs::read_dir(&target).await.map_err(map_fs_io_err)?;
        let mut entries = Vec::new();
        while let Some(entry) = reader.next_entry().await.map_err(map_fs_io_err)? {
            if entries.len() >= MAX_LIST_ENTRIES {
                tracing::warn!(
                    dir = %display_path(&target),
                    limit = MAX_LIST_ENTRIES,
                    "目录条目数达到单次列表上限，已截断返回"
                );
                break;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name == ".git" {
                continue;
            }
            let child = entry.path();
            // 对所有条目（含非软链）无条件执行敏感策略过滤，避免工作区位于 data_dir 内或上级时绕过防护。
            if policy.is_sensitive(&child) {
                continue;
            }
            let Ok(sym_meta) = tokio::fs::symlink_metadata(&child).await else {
                continue;
            };
            let child_meta = if sym_meta.file_type().is_symlink() {
                let Ok(real) = tokio::fs::canonicalize(&child).await else {
                    continue;
                };
                if policy.is_sensitive(&real) {
                    continue;
                }
                let Ok(meta) = tokio::fs::metadata(&real).await else {
                    continue;
                };
                // 跳过指向任一逻辑已访问祖先或其父目录的软链（覆盖自指、祖先与 A<->B 多跳互指环）。
                if meta.is_dir() && visited_ancestors.iter().any(|anc| anc.starts_with(&real)) {
                    continue;
                }
                meta
            } else {
                sym_meta
            };
            // 同步拦截指向 Hub 敏感文件的硬链接，避免暴露其存在与精确大小。
            if child_meta.is_file() && policy.is_sensitive_inode(&child_meta) {
                continue;
            }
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
        if abs_path.to_str().is_none() {
            return Err(WorkspaceError::InvalidPath("文件路径不是 UTF-8".into()));
        }
        let shown = external_files::normalize_display_path(abs_path);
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
        let canon_root = tokio::fs::canonicalize(root)
            .await
            .map_err(|err| WorkspaceError::NotFound(format!("{}: {err}", display_path(root))))?;
        let data_dir = self.data_dir.clone();
        file_search::search_workspace(canon_root, data_dir, needle)
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))
    }
}

#[cfg(test)]
#[path = "files_tests.rs"]
mod tests;
