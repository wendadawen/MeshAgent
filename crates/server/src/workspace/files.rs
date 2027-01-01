//! 本机目录选择与工作区只读文件浏览、预览及搜索（放开非敏感外部软链浏览，严格拦截敏感凭据）。

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

use mesh_protocol::{DirEntryInfo, FileChunk, FileContent, FileEntry, FileSearchMatch};

use crate::workspace::external_files::{self, PathPolicy};
use crate::workspace::files_git;
use crate::workspace::traits::{DirListing, WorkspaceError};

use super::file_content::{read_file_chunk, read_file_content};
use super::file_search;

#[cfg(test)]
use file_search::{MAX_SEARCH_FILE_BYTES, MAX_SEARCH_MATCHES};

/// 本机文件系统实现（缓存不可变 `Arc<PathPolicy>`，目录遍历合入单次 `spawn_blocking`）。
#[derive(Clone)]
pub struct LocalFileSystem {
    data_dir: PathBuf,
    searches: Arc<file_search::Searches>,
    policy_cache: Arc<OnceLock<Arc<PathPolicy>>>,
}

impl std::fmt::Debug for LocalFileSystem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalFileSystem")
            .field("data_dir", &self.data_dir)
            .finish()
    }
}

/// 提取 Unix 多硬链接文件 `(dev, ino)` 供批量移出异步运行时核查（`nlink <= 1` 或非 Unix 返回 `None`）。
fn multi_hardlink_inode(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        (meta.is_file() && meta.nlink() > 1).then(|| (meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

impl LocalFileSystem {
    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            searches: Default::default(),
            policy_cache: Arc::new(OnceLock::new()),
        }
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

const MAX_SEARCH_QUERY_CHARS: usize = 256;
const MAX_SEARCH_QUERY_BYTES: usize = 1024;

#[path = "files_listing.rs"]
mod listing;
use listing::{list_dirs_sync, list_files_sync};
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
    async fn load_path_policy(&self) -> Result<Arc<PathPolicy>, WorkspaceError> {
        if let Some(cached) = self.policy_cache.get() {
            return Ok(Arc::clone(cached));
        }
        let data = self.data_dir.clone();
        let cache = Arc::clone(&self.policy_cache);
        tokio::task::spawn_blocking(move || {
            Arc::clone(cache.get_or_init(|| Arc::new(PathPolicy::new(&data))))
        })
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))
    }

    /// 列出指定路径下的子目录（`path` 为空时默认用户主目录），单次 `spawn_blocking` 完成遍历与敏感拦截。
    pub async fn list_dirs(&self, path: Option<&str>) -> Result<DirListing, WorkspaceError> {
        self.dirs_page(path, None).await
    }
    pub(crate) async fn dirs_page(
        &self,
        path: Option<&str>,
        after: Option<String>,
    ) -> Result<DirListing, WorkspaceError> {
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
        tokio::task::spawn_blocking(move || list_dirs_sync(&raw, &policy, after.as_deref()))
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))?
    }

    /// 列出项目根目录下指定子目录的文件与子文件夹（支持浏览指向非敏感外部目录的软链，防单跳与多跳循环递归）。
    pub async fn list_files(
        &self,
        root: &Path,
        rel_path: Option<&str>,
    ) -> Result<Vec<FileEntry>, WorkspaceError> {
        let (entries, _) = self.files_page(root, rel_path, None).await?;
        Ok(entries)
    }

    pub(crate) async fn files_page(
        &self,
        root: &Path,
        rel_path: Option<&str>,
        after: Option<String>,
    ) -> Result<(Vec<FileEntry>, Option<String>), WorkspaceError> {
        self.list_files_with_limit(root, rel_path, MAX_LIST_ENTRIES, after)
            .await
    }
    async fn list_files_with_limit(
        &self,
        root: &Path,
        rel_path: Option<&str>,
        limit: usize,
        after: Option<String>,
    ) -> Result<(Vec<FileEntry>, Option<String>), WorkspaceError> {
        let policy = self.load_path_policy().await?;
        let (canon_root, target, visited_ancestors) =
            resolve_browse_path_with_policy(root, rel_path, &policy).await?;
        let rel_base = rel_path.unwrap_or_default().to_owned();
        let target_for_scan = target.clone();
        let (entries, capped) = tokio::task::spawn_blocking(move || {
            list_files_sync(
                &target_for_scan,
                &rel_base,
                &visited_ancestors,
                &policy,
                limit,
                after.as_deref(),
            )
        })
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))??;
        let annotated =
            files_git::annotate_entries(&canon_root, &target, &self.data_dir, entries).await?;
        Ok((annotated, capped))
    }

    /// 预览已通过鉴权的规范化路径（自动截断大文本，图片与 PDF 按预览上限返回）。
    pub async fn read_external_file(&self, abs_path: &Path) -> Result<FileContent, WorkspaceError> {
        if abs_path.to_str().is_none() {
            return Err(WorkspaceError::InvalidPath("文件路径不是 UTF-8".into()));
        }
        let policy = self.load_path_policy().await?;
        let shown = external_files::normalize_display_path(abs_path);
        read_file_content(abs_path, shown, policy).await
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
        let policy = self.load_path_policy().await?;
        read_file_chunk(path, offset, revision, policy).await
    }

    /// 在项目根目录内统一搜索（文件名优先并兼顾文本内容，自动跳过 `.git`/`node_modules`/`target`）。
    pub async fn search_files(
        &self,
        root: &Path,
        query: &str,
    ) -> Result<Vec<FileSearchMatch>, WorkspaceError> {
        self.search_for(root, query, uuid::Uuid::new_v4(), "")
            .await
            .map(|v| v.0)
    }
    pub(crate) async fn search_for(
        &self,
        root: &Path,
        query: &str,
        conn: uuid::Uuid,
        sid: &str,
    ) -> Result<(Vec<FileSearchMatch>, bool), WorkspaceError> {
        let stop = self.searches.start(conn, sid);
        if query.len() > MAX_SEARCH_QUERY_BYTES * 2 {
            return Err(WorkspaceError::InvalidPath("搜索关键词超出长度上限".into()));
        }
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok((Vec::new(), false));
        }
        if trimmed.len() > MAX_SEARCH_QUERY_BYTES
            || trimmed.chars().count() > MAX_SEARCH_QUERY_CHARS
        {
            return Err(WorkspaceError::InvalidPath(
                "搜索关键词超出长度上限（256 字符 / 1024 字节）".into(),
            ));
        }
        let needle = trimmed.to_lowercase();
        let canon_root = tokio::fs::canonicalize(root)
            .await
            .map_err(|err| WorkspaceError::NotFound(format!("{}: {err}", display_path(root))))?;
        let policy = self.load_path_policy().await?;
        file_search::search_workspace(canon_root, policy, needle, stop)
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))
    }
}

#[cfg(test)]
#[path = "files_tests.rs"]
mod tests;
