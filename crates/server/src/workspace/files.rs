//! 本机目录选择与工作区只读文件浏览、预览及搜索（严格路径沙箱禁越界）。

use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use mesh_protocol::{DirEntryInfo, FileContent, FileEntry, FileSearchMatch};

use crate::workspace::external_files;
use crate::workspace::traits::{DirListing, FileSystem, WorkspaceError};

const MAX_CODE_READ_BYTES: usize = 1024 * 1024;
const MAX_RICH_DOC_READ_BYTES: usize = 16 * 1024 * 1024;
const MAX_BINARY_PREVIEW_BYTES: u64 = 20 * 1024 * 1024;
const MAX_SEARCH_MATCHES: usize = 120;
const MAX_SEARCH_FILE_BYTES: u64 = 512 * 1024;
const MAX_WALK_FILES: usize = 6_000;
const MAX_PREVIEW_CHARS: usize = 200;

const IGNORED_DIRS: &[&str] = &[
    ".git",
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
#[derive(Debug, Default, Clone)]
pub struct LocalFileSystem {
    data_dir: Option<PathBuf>,
}

impl LocalFileSystem {
    pub fn new() -> Self {
        Self { data_dir: None }
    }

    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dir: Some(data_dir),
        }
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

fn to_slash_path(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

async fn resolve_jailed_path(
    root: &Path,
    rel_path: Option<&str>,
) -> Result<(PathBuf, PathBuf), WorkspaceError> {
    let canon_root = tokio::fs::canonicalize(root)
        .await
        .map_err(|err| WorkspaceError::NotFound(format!("{}: {err}", display_path(root))))?;
    let rel = rel_path.unwrap_or("").trim().trim_start_matches('/');
    if rel.is_empty() {
        return Ok((canon_root.clone(), canon_root));
    }
    let rel_buf = PathBuf::from(rel);
    for comp in rel_buf.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(WorkspaceError::InvalidPath(format!(
                "禁止越界访问路径: {rel}"
            )));
        }
    }
    let candidate = canon_root.join(&rel_buf);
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

fn preview_mime_for_path(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        "svg" => Some("image/svg+xml"),
        "pdf" => Some("application/pdf"),
        _ => None,
    }
}

fn text_read_limit_for_path(path: &Path) -> usize {
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".canvas.data.json"))
    {
        return MAX_RICH_DOC_READ_BYTES;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("html" | "htm" | "svg" | "md" | "markdown" | "mdx") => MAX_RICH_DOC_READ_BYTES,
        _ => MAX_CODE_READ_BYTES,
    }
}

fn is_probably_binary(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(8192)];
    sample.contains(&0)
}

async fn read_file_content(
    target: &Path,
    display_path_str: String,
) -> Result<FileContent, WorkspaceError> {
    let meta = tokio::fs::metadata(target)
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    if !meta.is_file() {
        return Err(WorkspaceError::InvalidPath("目标不是普通文件".into()));
    }
    let size = meta.len();
    let preview_mime = preview_mime_for_path(target);
    if let Some(mime) = preview_mime
        && mime != "image/svg+xml"
    {
        if size <= MAX_BINARY_PREVIEW_BYTES {
            let raw = tokio::fs::read(target)
                .await
                .map_err(|err| WorkspaceError::Io(err.to_string()))?;
            return Ok(FileContent {
                path: display_path_str,
                content: String::new(),
                truncated: false,
                binary: true,
                total_lines: 0,
                size,
                mime_type: Some(mime.to_owned()),
                data_base64: Some(BASE64.encode(&raw)),
            });
        }
        return Ok(FileContent {
            path: display_path_str,
            content: String::new(),
            truncated: true,
            binary: true,
            total_lines: 0,
            size,
            mime_type: Some(mime.to_owned()),
            data_base64: None,
        });
    }

    let read_limit = text_read_limit_for_path(target);
    let mut file = tokio::fs::File::open(target)
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    let mut buf = Vec::with_capacity((size as usize).min(read_limit + 1));
    use tokio::io::AsyncReadExt;
    (&mut file)
        .take((read_limit + 1) as u64)
        .read_to_end(&mut buf)
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;

    let truncated = buf.len() > read_limit || size > read_limit as u64;
    if buf.len() > read_limit {
        buf.truncate(read_limit);
    }
    if is_probably_binary(&buf) {
        return Ok(FileContent {
            path: display_path_str,
            content: String::new(),
            truncated: false,
            binary: true,
            total_lines: 0,
            size,
            mime_type: None,
            data_base64: None,
        });
    }
    let svg_b64 = if preview_mime == Some("image/svg+xml") && !truncated {
        Some(BASE64.encode(&buf))
    } else {
        None
    };
    let content = String::from_utf8_lossy(&buf).into_owned();
    let total_lines = content.lines().count() as u32;
    Ok(FileContent {
        path: display_path_str,
        content,
        truncated,
        binary: false,
        total_lines,
        size,
        mime_type: preview_mime.map(str::to_owned),
        data_base64: svg_b64,
    })
}

#[async_trait]
impl FileSystem for LocalFileSystem {
    async fn list_dirs(&self, path: Option<&str>) -> Result<DirListing, WorkspaceError> {
        let raw = match path.map(str::trim).filter(|s| !s.is_empty()) {
            Some(value) if value == "~" || value.starts_with("~/") || value.starts_with("~\\") => {
                crate::workspace::external_files::expand_tilde_path(value)?
            }
            Some(value) => PathBuf::from(value),
            None => home_dir()?,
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
            let name = entry.file_name().to_string_lossy().into_owned();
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
                meta
            } else {
                sym_meta
            };
            let rel = child
                .strip_prefix(&canon_root)
                .map(to_slash_path)
                .unwrap_or_else(|_| name.clone());
            entries.push(FileEntry {
                name,
                path: rel,
                is_dir: child_meta.is_dir(),
                size: if child_meta.is_dir() {
                    0
                } else {
                    child_meta.len()
                },
            });
        }
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(entries)
    }

    async fn read_file(&self, root: &Path, rel_path: &str) -> Result<FileContent, WorkspaceError> {
        let (canon_root, target) = resolve_jailed_path(root, Some(rel_path)).await?;
        let display_rel = target
            .strip_prefix(&canon_root)
            .map(to_slash_path)
            .unwrap_or_else(|_| rel_path.to_owned());
        read_file_content(&target, display_rel).await
    }

    async fn read_external_file(&self, abs_path: &Path) -> Result<FileContent, WorkspaceError> {
        let target = tokio::fs::canonicalize(abs_path).await.map_err(|err| {
            WorkspaceError::NotFound(format!("{}: {err}", display_path(abs_path)))
        })?;
        let shown = display_path(&target).replace('\\', "/");
        read_file_content(&target, shown).await
    }

    async fn search_files(
        &self,
        root: &Path,
        query: &str,
        search_content: bool,
    ) -> Result<Vec<FileSearchMatch>, WorkspaceError> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Ok(Vec::new());
        }
        let (canon_root, _) = resolve_jailed_path(root, None).await?;
        let data_dir = self.data_dir.clone().unwrap_or_default();
        tokio::task::spawn_blocking(move || {
            search_blocking(&canon_root, &data_dir, &needle, search_content)
        })
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))
    }
}

fn search_blocking(
    root: &Path,
    data_dir: &Path,
    needle: &str,
    search_content: bool,
) -> Vec<FileSearchMatch> {
    let mut matches = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;

    while let Some(dir) = stack.pop() {
        if matches.len() >= MAX_SEARCH_MATCHES || visited >= MAX_WALK_FILES {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|x| x.path())).collect();
        children.sort();
        for path in children {
            if matches.len() >= MAX_SEARCH_MATCHES || visited >= MAX_WALK_FILES {
                break;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if !IGNORED_DIRS.contains(&name.as_str()) {
                    stack.push(path);
                }
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            // 硬拦截敏感凭据/密钥文件，杜绝经工作区全文检索（WorkspaceSearchFiles）外泄 .env / *.key / auth.json 等。
            if external_files::is_sensitive_path(&path, data_dir) {
                continue;
            }
            visited += 1;
            let rel = path
                .strip_prefix(root)
                .map(to_slash_path)
                .unwrap_or_else(|_| name.clone());

            if !search_content {
                if rel.to_lowercase().contains(needle) {
                    matches.push(FileSearchMatch {
                        path: rel,
                        line: None,
                        preview: None,
                    });
                }
                continue;
            }
            if meta.len() > MAX_SEARCH_FILE_BYTES {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            if is_probably_binary(&bytes) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            for (idx, line) in text.lines().enumerate() {
                if line.to_lowercase().contains(needle) {
                    let trimmed = line.trim();
                    let preview: String = trimmed.chars().take(MAX_PREVIEW_CHARS).collect();
                    matches.push(FileSearchMatch {
                        path: rel.clone(),
                        line: Some((idx + 1) as u32),
                        preview: Some(preview),
                    });
                    if matches.len() >= MAX_SEARCH_MATCHES {
                        break;
                    }
                }
            }
        }
    }
    matches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lists_reads_searches_and_blocks_traversal() -> Result<(), String> {
        let root = std::env::temp_dir().join(format!("mesh-fs-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(root.join("src"))
            .await
            .map_err(|e| e.to_string())?;
        tokio::fs::create_dir_all(root.join("node_modules/pkg"))
            .await
            .map_err(|e| e.to_string())?;
        tokio::fs::write(
            root.join("src/main.rs"),
            "fn main() {\n    println!(\"hello_mesh\");\n}\n",
        )
        .await
        .map_err(|e| e.to_string())?;
        tokio::fs::write(root.join("bin.dat"), [0u8, 1, 2, 3])
            .await
            .map_err(|e| e.to_string())?;
        tokio::fs::write(root.join("node_modules/pkg/a.js"), "hello_mesh")
            .await
            .map_err(|e| e.to_string())?;
        tokio::fs::write(root.join(".env"), "API_KEY=hello_mesh_secret")
            .await
            .map_err(|e| e.to_string())?;
        tokio::fs::write(root.join("server.key"), "hello_mesh_private_key")
            .await
            .map_err(|e| e.to_string())?;

        let fs = LocalFileSystem::new();
        let top = fs
            .list_files(&root, None)
            .await
            .map_err(|e| e.to_string())?;
        assert!(top.iter().any(|e| e.path == "src" && e.is_dir));
        assert!(top.iter().any(|e| e.path == "bin.dat" && !e.is_dir));

        // 越界访问必须被拦截
        assert!(fs.read_file(&root, "../etc/passwd").await.is_err());

        let rs = fs
            .read_file(&root, "src/main.rs")
            .await
            .map_err(|e| e.to_string())?;
        assert!(!rs.binary && !rs.truncated && rs.total_lines == 3);
        assert!(rs.content.contains("hello_mesh"));

        let bin = fs
            .read_file(&root, "bin.dat")
            .await
            .map_err(|e| e.to_string())?;
        assert!(bin.binary);

        let by_name = fs
            .search_files(&root, "main.rs", false)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].path, "src/main.rs");

        let by_content = fs
            .search_files(&root, "hello_mesh", true)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(by_content.len(), 1);
        assert_eq!(by_content[0].line, Some(2));

        // PDF 按二进制 Base64 预览返回 application/pdf
        tokio::fs::write(root.join("paper.pdf"), b"%PDF-1.7\n")
            .await
            .map_err(|e| e.to_string())?;
        let pdf = fs
            .read_file(&root, "paper.pdf")
            .await
            .map_err(|e| e.to_string())?;
        assert!(pdf.binary && !pdf.truncated);
        assert_eq!(pdf.mime_type.as_deref(), Some("application/pdf"));
        assert!(pdf.data_base64.is_some());

        // `~` 路径跳转应正确展开到用户主目录
        let home_list = fs.list_dirs(Some("~")).await.map_err(|e| e.to_string())?;
        assert!(!home_list.current.is_empty() && !home_list.current.contains('~'));

        let _ = tokio::fs::remove_dir_all(&root).await;
        Ok(())
    }
}
