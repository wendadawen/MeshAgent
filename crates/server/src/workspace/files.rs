//! 本机目录选择与工作区只读文件浏览、预览及搜索（严格路径沙箱禁越界）。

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
pub fn to_slash_path(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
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
    let rel = rel_path.unwrap_or("").trim_start_matches('/');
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
                // 跳过指向当前目录或任一祖先目录的软链（如 `a/back -> ..`、`sub/self -> .`），防止前端目录树递归死循环。
                if meta.is_dir() && target.starts_with(&real) {
                    continue;
                }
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
        files_git::annotate_entries(&canon_root, &target, &self.data_dir, &mut entries).await;
        Ok(entries)
    }

    async fn read_external_file(&self, abs_path: &Path) -> Result<FileContent, WorkspaceError> {
        let shown = display_path(abs_path).replace('\\', "/");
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

    while let Some(dir) = stack.pop() {
        if name_matches.len() >= MAX_SEARCH_MATCHES || visited >= MAX_WALK_FILES {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|x| x.path())).collect();
        children.sort();
        for path in children {
            if name_matches.len() >= MAX_SEARCH_MATCHES || visited >= MAX_WALK_FILES {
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
mod tests {
    use super::*;

    type TestRes = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn ensure_safe_rel_path_accepts_special_names_and_rejects_traversal() {
        for ok in ["docs/v1..v2.md", "-notes.txt", ":draft.md", "src/lib.rs"] {
            assert_eq!(ensure_safe_rel_path(ok).ok(), Some(ok));
        }
        for bad in ["", "../etc", "a/../b", "/etc/passwd", "a\0b"] {
            assert!(ensure_safe_rel_path(bad).is_err());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn list_files_skips_ancestor_and_self_directory_symlinks() -> TestRes {
        let root = std::env::temp_dir().join(format!("mesh-fs-loop-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(root.join("a/sub")).await?;
        tokio::fs::create_dir_all(root.join("sibling")).await?;
        tokio::fs::write(root.join("a/keep.txt"), "ok").await?;
        std::os::unix::fs::symlink("..", root.join("a/back"))?;
        std::os::unix::fs::symlink(".", root.join("a/sub/self"))?;
        std::os::unix::fs::symlink("../..", root.join("a/sub/up"))?;
        std::os::unix::fs::symlink("../sibling", root.join("a/to_sibling"))?;

        let fs = LocalFileSystem::with_data_dir(PathBuf::new());
        let a_names: Vec<_> = fs
            .list_files(&root, Some("a"))
            .await?
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(!a_names.contains(&"back".to_owned()));
        assert!(a_names.contains(&"sub".to_owned()));
        assert!(a_names.contains(&"to_sibling".to_owned()));
        assert!(a_names.contains(&"keep.txt".to_owned()));

        let sub_entries = fs.list_files(&root, Some("a/sub")).await?;
        assert!(sub_entries.is_empty(), "自指与祖先目录软链应全部跳过");

        let _ = tokio::fs::remove_dir_all(&root).await;
        Ok(())
    }

    #[tokio::test]
    async fn lists_reads_searches_and_blocks_traversal() -> TestRes {
        let root = std::env::temp_dir().join(format!("mesh-fs-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(root.join("src")).await?;
        tokio::fs::create_dir_all(root.join("node_modules/pkg")).await?;
        tokio::fs::write(
            root.join("src/main.rs"),
            "fn main() {\n    println!(\"hello_mesh\");\n}\n",
        )
        .await?;
        tokio::fs::write(root.join("bin.dat"), [0u8, 1, 2, 3]).await?;
        tokio::fs::write(root.join("node_modules/pkg/a.js"), "hello_mesh").await?;
        tokio::fs::write(root.join(".env"), "API_KEY=hello_mesh_secret").await?;
        tokio::fs::write(root.join("server.key"), "hello_mesh_private_key").await?;

        let fs = LocalFileSystem::with_data_dir(PathBuf::new());
        let top = fs.list_files(&root, None).await?;
        assert!(top.iter().any(|e| e.path == "src" && e.is_dir));
        assert!(top.iter().any(|e| e.path == "bin.dat" && !e.is_dir));
        // 越界访问必须被拦截
        assert!(fs.list_files(&root, Some("../etc")).await.is_err());

        let main_rs = tokio::fs::canonicalize(root.join("src/main.rs")).await?;
        let rs = fs.read_external_file(&main_rs).await?;
        assert!(!rs.binary && !rs.truncated && rs.content.lines().count() == 3);
        assert!(rs.content.contains("hello_mesh"));

        let bin_dat = tokio::fs::canonicalize(root.join("bin.dat")).await?;
        let bin = fs.read_external_file(&bin_dat).await?;
        assert!(bin.binary);

        let by_name = fs.search_files(&root, "main.rs").await?;
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].path, "src/main.rs");
        assert_eq!(by_name[0].line, None);

        let by_content = fs.search_files(&root, "hello_mesh").await?;
        assert_eq!(by_content.len(), 1);
        assert_eq!(by_content[0].line, Some(2));

        let spaced = root.join(" 含空格 ");
        tokio::fs::create_dir(&spaced).await?;
        tokio::fs::write(spaced.join(" 图.svg"), "<svg/>").await?;
        let entries = fs.list_files(&root, Some(" 含空格 ")).await?;
        assert_eq!(entries[0].path, " 含空格 / 图.svg");
        let svg_path = tokio::fs::canonicalize(spaced.join(" 图.svg")).await?;
        let svg = fs.read_external_file(&svg_path).await?;
        assert_eq!(svg.content, "<svg/>");
        assert_eq!(svg.mime_type.as_deref(), Some("image/svg+xml"));
        assert!(svg.data_base64.is_none());

        // PDF 按二进制 Base64 预览返回 application/pdf
        tokio::fs::write(root.join("paper.pdf"), b"%PDF-1.7\n").await?;
        let pdf_path = tokio::fs::canonicalize(root.join("paper.pdf")).await?;
        let pdf = fs.read_external_file(&pdf_path).await?;
        assert!(pdf.binary && !pdf.truncated);
        assert_eq!(pdf.mime_type.as_deref(), Some("application/pdf"));
        assert!(pdf.data_base64.is_some());

        // `~` 路径跳转应正确展开到用户主目录
        let home_list = fs.list_dirs(Some("~")).await?;
        assert!(!home_list.current.is_empty() && !home_list.current.contains('~'));

        let _ = tokio::fs::remove_dir_all(&root).await;
        Ok(())
    }

    #[tokio::test]
    async fn unified_search_prioritizes_filenames_and_enforces_bounds_and_security() -> TestRes {
        let root = std::env::temp_dir().join(format!("mesh-fs-unified-{}", uuid::Uuid::new_v4()));
        let outside =
            std::env::temp_dir().join(format!("mesh-fs-outside-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(root.join("sub")).await?;
        tokio::fs::create_dir_all(&outside).await?;
        // 字母序更靠前的纯内容命中文件 + 同时命中文件名与内容的文件 + 纯文件名命中文件。
        tokio::fs::write(
            root.join("a_content_only.rs"),
            "let x = \"alpha_token\";\nlet y = 1;\n",
        )
        .await?;
        tokio::fs::write(
            root.join("z_alpha_token.rs"),
            "fn alpha_token() {\n    // alpha_token detail\n}\n",
        )
        .await?;
        tokio::fs::write(root.join("sub/alpha_token_only.md"), "无正文关键词\n").await?;
        // 敏感文件与指向工作区外的软链（文件与目录）必须持续拦截。
        tokio::fs::write(root.join(".env"), "SECRET=alpha_token\n").await?;
        tokio::fs::write(root.join("alpha_token.key"), "alpha_token").await?;
        tokio::fs::write(outside.join("leak.rs"), "alpha_token_outside").await?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("leak.rs"), root.join("alpha_token_link.rs"))?;
            std::os::unix::fs::symlink(&outside, root.join("alpha_token_dir"))?;
        }
        // 大文件（超过单文件内容扫描上限）不读正文，但文件名仍可命中。
        let oversized = vec![b'a'; (MAX_SEARCH_FILE_BYTES as usize) + 128];
        tokio::fs::write(root.join("big_alpha_token.txt"), oversized).await?;

        let fs = LocalFileSystem::with_data_dir(PathBuf::new());
        assert!(fs.search_files(&root, "   ").await?.is_empty());

        let hits = fs.search_files(&root, "ALPHA_TOKEN").await?;
        // 不得泄露敏感文件或软链目标。
        assert!(hits.iter().all(|m| {
            !m.path.contains(".env")
                && !m.path.ends_with(".key")
                && !m.path.contains("link")
                && !m.path.contains("leak")
        }));
        // 所有文件名命中（line = None）必须严格排在所有内容命中（line = Some）之前。
        let first_content_idx = hits
            .iter()
            .position(|m| m.line.is_some())
            .ok_or("应包含内容命中")?;
        assert!(first_content_idx >= 3, "应至少包含 3 条文件名命中");
        assert!(hits[..first_content_idx].iter().all(|m| m.line.is_none()));
        assert!(hits[first_content_idx..].iter().all(|m| m.line.is_some()));
        // 同时命中文件名与内容的 z_alpha_token.rs：文件名条目在前，正文行号条目在后且互不混淆。
        assert!(
            hits[..first_content_idx]
                .iter()
                .any(|m| m.path == "z_alpha_token.rs" && m.line.is_none() && m.preview.is_none())
        );
        assert!(
            hits[..first_content_idx]
                .iter()
                .any(|m| m.path == "big_alpha_token.txt" && m.line.is_none())
        );
        let z_content: Vec<u32> = hits[first_content_idx..]
            .iter()
            .filter(|m| m.path == "z_alpha_token.rs")
            .filter_map(|m| m.line)
            .collect();
        assert_eq!(z_content, vec![1, 2]);

        // 大量正文命中挤满上限时，后扫描到的文件名命中仍必须优先排在最前且总条数受控。
        let many_lines = "cap_burst_kw line\n".repeat(MAX_SEARCH_MATCHES + 30);
        tokio::fs::write(root.join("a_many_hits.txt"), many_lines).await?;
        tokio::fs::write(root.join("zz_cap_burst_kw.rs"), "no body match\n").await?;
        let capped = fs.search_files(&root, "cap_burst_kw").await?;
        assert_eq!(capped.len(), MAX_SEARCH_MATCHES);
        assert_eq!(capped[0].path, "zz_cap_burst_kw.rs");
        assert_eq!(capped[0].line, None);

        let _ = tokio::fs::remove_dir_all(&root).await;
        let _ = tokio::fs::remove_dir_all(&outside).await;
        Ok(())
    }
}
