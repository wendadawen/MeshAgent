//! 本机目录选择与工作区只读文件浏览、预览及搜索（严格路径沙箱禁越界）。

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use mesh_protocol::{DirEntryInfo, FileChunk, FileContent, FileEntry, FileSearchMatch};

use crate::workspace::external_files;
use crate::workspace::files_git;
use crate::workspace::traits::{DirListing, FileSystem, WorkspaceError};

use super::file_content::{is_probably_binary, read_file_chunk, read_file_content};

const MAX_SEARCH_MATCHES: usize = 120;
const MAX_SEARCH_FILE_BYTES: u64 = 512 * 1024;
const MAX_WALK_FILES: usize = 6_000;
const MAX_WALK_ENTRIES: usize = 24_000;
const MAX_PREVIEW_CHARS: usize = 200;

const IGNORED_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".venv",
    "__pycache__",
];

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

async fn resolve_jailed_path(
    root: &Path,
    rel_path: Option<&str>,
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
        return Err(WorkspaceError::InvalidPath(format!(
            "路径超出项目根目录范围: {rel}"
        )));
    }
    Ok((canon_root, canon_target))
}

#[async_trait]
impl FileSystem for LocalFileSystem {
    async fn list_dirs(&self, path: Option<&str>) -> Result<DirListing, WorkspaceError> {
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

    async fn list_files(
        &self,
        root: &Path,
        rel_path: Option<&str>,
    ) -> Result<Vec<FileEntry>, WorkspaceError> {
        let (canon_root, target) = resolve_jailed_path(root, rel_path).await?;
        let meta = tokio::fs::metadata(&target)
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))?;
        if !meta.is_dir() {
            return Err(WorkspaceError::InvalidPath("目标不是目录".into()));
        }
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
                // 符号链接仅在解析目标仍位于工作区根内时才暴露元数据，防止探测宿主机外部文件。
                let Ok(real) = tokio::fs::canonicalize(&child).await else {
                    continue;
                };
                if !real.starts_with(&canon_root) {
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

    async fn read_external_file(&self, abs_path: &Path) -> Result<FileContent, WorkspaceError> {
        let shown = abs_path
            .to_str()
            .ok_or_else(|| WorkspaceError::InvalidPath("文件路径不是 UTF-8".into()))?
            .replace('\\', "/");
        read_file_content(abs_path, shown).await
    }

    async fn read_file_chunk(
        &self,
        path: &Path,
        offset: u64,
        revision: Option<&str>,
    ) -> Result<FileChunk, WorkspaceError> {
        read_file_chunk(path, offset, revision).await
    }

    async fn search_files(
        &self,
        root: &Path,
        query: &str,
    ) -> Result<Vec<FileSearchMatch>, WorkspaceError> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Ok(Vec::new());
        }
        let (canon_root, _) = resolve_jailed_path(root, None).await?;
        let data_dir = self.data_dir.clone();
        tokio::task::spawn_blocking(move || search_blocking(&canon_root, &data_dir, &needle))
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))
    }
}

fn search_blocking(root: &Path, data_dir: &Path, needle: &str) -> Vec<FileSearchMatch> {
    let mut name_matches = Vec::new();
    let mut content_matches = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    let mut remaining = MAX_WALK_ENTRIES;
    let policy = external_files::PathPolicy::new(data_dir);

    while let Some(dir) = stack.pop() {
        if name_matches.len() >= MAX_SEARCH_MATCHES || visited >= MAX_WALK_FILES || remaining == 0 {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        // 预算覆盖目录、跳过项和读取错误，在收集排序前限流。
        let mut children: Vec<PathBuf> = entries
            .take(remaining)
            .inspect(|_| remaining -= 1)
            .filter_map(|e| e.ok().map(|x| x.path()))
            .collect();
        children.sort();
        for path in children {
            if name_matches.len() >= MAX_SEARCH_MATCHES || visited >= MAX_WALK_FILES {
                break;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name == ".git" {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if !IGNORED_DIRS.contains(&name) {
                    stack.push(path);
                }
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            // 硬拦截敏感凭据/密钥文件，杜绝经工作区全文检索（WorkspaceSearchFiles）外泄 .env / *.key / auth.json 等。
            if policy.is_sensitive(&path) {
                continue;
            }
            visited += 1;
            let Some(rel) = path.strip_prefix(root).ok().and_then(to_slash_path) else {
                continue;
            };
            if rel.to_lowercase().contains(needle) {
                name_matches.push(FileSearchMatch {
                    path: rel.clone(),
                    line: None,
                    preview: None,
                });
            }
            let content_cap = MAX_SEARCH_MATCHES.saturating_sub(name_matches.len());
            if content_matches.len() >= content_cap || meta.len() > MAX_SEARCH_FILE_BYTES {
                continue;
            }
            let Ok(file) = std::fs::File::open(&path) else {
                continue;
            };
            let mut bytes = Vec::new();
            if !file.metadata().is_ok_and(|m| m.is_file())
                || file
                    .take(MAX_SEARCH_FILE_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .is_err()
                || bytes.len() as u64 > MAX_SEARCH_FILE_BYTES
                || is_probably_binary(&bytes)
            {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            for (idx, line) in text.lines().enumerate() {
                if line.to_lowercase().contains(needle) {
                    let trimmed = line.trim();
                    let preview: String = trimmed.chars().take(MAX_PREVIEW_CHARS).collect();
                    content_matches.push(FileSearchMatch {
                        path: rel.clone(),
                        line: Some((idx + 1) as u32),
                        preview: Some(preview),
                    });
                    if content_matches.len() >= content_cap {
                        break;
                    }
                }
            }
        }
    }
    name_matches.extend(content_matches);
    name_matches.truncate(MAX_SEARCH_MATCHES);
    name_matches
}

#[cfg(test)]
#[path = "files_tests.rs"]
mod tests;
