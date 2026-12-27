//! 浏览器下载目录与受控文件上传路径安全校验（复用 `PathPolicy` 与会话级 `browser-output/<hash16>/` 隔离）。

use std::path::{Component, Path, PathBuf};

use crate::fs_util::ensure_real_dir;
use crate::workspace::external_files::{
    PathPolicy, expand_tilde_path, is_absolute_path_str, lexical_normalize, path_starts_with_safe,
    strip_verbatim_prefix,
};
use crate::workspace::traits::WorkspaceError;

/// 单次文件选择允许回填的最大文件数量。
const MAX_UPLOAD_FILES: usize = 16;

/// 逐段解析本地路径：剥离 `\\?\`，对已存在段调用 `canonicalize` 解开符号链接；
/// 遇到悬空符号链接立即拒绝，未存在尾部交由 `external_files::lexical_normalize` 统一归一化。
fn resolve_path_for_policy(path: &Path) -> Result<PathBuf, WorkspaceError> {
    let stripped = strip_verbatim_prefix(&path.to_string_lossy());
    let mut cur = PathBuf::new();
    let mut has_root = false;
    let mut normal_depth = 0usize;
    for comp in Path::new(&stripped).components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => {
                has_root = true;
                cur.push(comp.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    cur.pop();
                    normal_depth -= 1;
                } else if !has_root {
                    cur.push("..");
                }
            }
            Component::Normal(seg) => {
                cur.push(seg);
                normal_depth += 1;
                match std::fs::canonicalize(&cur) {
                    Ok(canon) => {
                        cur = PathBuf::from(strip_verbatim_prefix(&canon.to_string_lossy()));
                        has_root = cur.has_root();
                        normal_depth = cur
                            .components()
                            .filter(|c| matches!(c, Component::Normal(_)))
                            .count();
                    }
                    Err(_)
                        if std::fs::symlink_metadata(&cur)
                            .is_ok_and(|meta| meta.file_type().is_symlink()) =>
                    {
                        return Err(WorkspaceError::InvalidPath(
                            "安全限制：拒绝解析悬空符号链接路径".into(),
                        ));
                    }
                    Err(_) => {}
                }
            }
        }
    }
    Ok(lexical_normalize(&cur))
}

/// 派生当前 `owner_id` 在 `<data_dir>/browser-output/` 下的 16 位十六进制私有子目录名。
fn owner_output_subdir_name(owner_id: &str) -> Result<String, &'static str> {
    if owner_id.trim().is_empty() {
        return Err("安全限制：缺少会话归属信息，拒绝访问浏览器输出目录");
    }
    let digest = crate::util::sha256_hex(owner_id.as_bytes());
    Ok(digest[..16].to_owned())
}

/// 为指定 `owner_id` 派生、创建并校验私有输出/下载子目录 `<data_dir>/browser-output/<hash16>`（返回已剥离 `\\?\` 的真实路径）。
pub(in crate::workspace) fn owner_download_subdir(
    data_dir: &Path,
    owner_id: &str,
) -> Result<PathBuf, &'static str> {
    let subdir_name = owner_output_subdir_name(owner_id)?;
    ensure_real_dir(data_dir, false).map_err(|_| "安全限制：浏览器数据目录无效")?;
    let output_dir = data_dir.join("browser-output");
    ensure_real_dir(&output_dir, true).map_err(|_| "安全限制：浏览器输出目录无效")?;
    let canonical_root =
        std::fs::canonicalize(&output_dir).map_err(|_| "安全限制：无法解析浏览器输出目录")?;
    let owner_dir = canonical_root.join(&subdir_name);
    ensure_real_dir(&owner_dir, true).map_err(|_| "安全限制：会话输出子目录无效")?;
    let canonical_owner =
        std::fs::canonicalize(&owner_dir).map_err(|_| "安全限制：无法解析会话输出子目录")?;
    if !canonical_owner.starts_with(&canonical_root) {
        return Err("安全限制：会话输出目录越界");
    }
    Ok(PathBuf::from(strip_verbatim_prefix(
        &canonical_owner.to_string_lossy(),
    )))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrowserOutputScope {
    Outside,
    OwnSubdir,
    ForeignOrRoot,
}

fn classify_browser_output_scope(
    path: &Path,
    data_dir: &Path,
    owner_id: &str,
) -> BrowserOutputScope {
    if data_dir.as_os_str().is_empty() {
        return BrowserOutputScope::Outside;
    }
    let normalized = lexical_normalize(path);
    let mut roots = Vec::with_capacity(3);
    let mut push_root = |p: PathBuf| {
        let candidate = lexical_normalize(&p);
        if !roots.contains(&candidate) {
            roots.push(candidate);
        }
    };
    push_root(data_dir.join("browser-output"));
    if let Ok(canon_data) = std::fs::canonicalize(data_dir) {
        push_root(canon_data.join("browser-output"));
    }
    if let Ok(canon_out) = std::fs::canonicalize(data_dir.join("browser-output")) {
        push_root(canon_out);
    }
    let mut matched_root = false;
    for root in &roots {
        if path_starts_with_safe(&normalized, root) {
            matched_root = true;
            let Ok(subdir_name) = owner_output_subdir_name(owner_id) else {
                return BrowserOutputScope::ForeignOrRoot;
            };
            let owner_root = root.join(subdir_name);
            if !path_starts_with_safe(&normalized, &owner_root) {
                return BrowserOutputScope::ForeignOrRoot;
            }
        }
    }
    if matched_root {
        BrowserOutputScope::OwnSubdir
    } else {
        BrowserOutputScope::Outside
    }
}

fn is_path_blocked_for_owner(
    policy: &PathPolicy,
    path: &Path,
    data_dir: &Path,
    owner_id: Option<&str>,
    block_data_root: bool,
) -> bool {
    if path.to_str().is_none() {
        return true;
    }
    if let Some(owner) = owner_id {
        match classify_browser_output_scope(path, data_dir, owner) {
            BrowserOutputScope::OwnSubdir => return false,
            BrowserOutputScope::ForeignOrRoot => return true,
            BrowserOutputScope::Outside => {}
        }
    }
    policy.is_sensitive(path) || (block_data_root && is_data_dir_root(path, data_dir))
}

fn same_host_path(a: &Path, b: &Path) -> bool {
    path_starts_with_safe(a, b) && path_starts_with_safe(b, a)
}

fn is_data_dir_root(path: &Path, data_dir: &Path) -> bool {
    if data_dir.as_os_str().is_empty() {
        return false;
    }
    same_host_path(path, data_dir)
        || std::fs::canonicalize(data_dir).is_ok_and(|canon| same_host_path(path, &canon))
}

/// 按 `PathPolicy` 与 `browser-output` 会话归属统一校验宿主机本地路径（覆盖尚未落盘目标、符号链接/悬空软链与 `..` 穿越），返回已剥离 `\\?\` 的规范化路径。
pub(in crate::workspace) fn check_path_allowed_for_owner(
    raw_path: &Path,
    data_dir: &Path,
    owner_id: Option<&str>,
    block_data_root: bool,
) -> Result<PathBuf, WorkspaceError> {
    let policy = PathPolicy::new(data_dir);
    let lexical = lexical_normalize(raw_path);
    let resolved = resolve_path_for_policy(raw_path)?;
    if is_path_blocked_for_owner(&policy, raw_path, data_dir, owner_id, false)
        || is_path_blocked_for_owner(&policy, &lexical, data_dir, owner_id, block_data_root)
        || is_path_blocked_for_owner(&policy, &resolved, data_dir, owner_id, block_data_root)
    {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：禁止访问 Hub 内部运行态目录或他会话输出目录".into(),
        ));
    }
    Ok(resolved)
}

fn has_multiple_hardlinks(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        meta.nlink() > 1
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

fn is_upload_meta_blocked(
    policy: &PathPolicy,
    canon: &Path,
    data_dir: &Path,
    owner_id: Option<&str>,
    meta: &std::fs::Metadata,
) -> bool {
    let in_own_subdir = owner_id.is_some_and(|owner| {
        classify_browser_output_scope(canon, data_dir, owner) == BrowserOutputScope::OwnSubdir
    });
    if in_own_subdir {
        // 本会话下载子目录属于 Hub 托管输出，正常文件仅单硬链；若出现多硬链可能指向密钥或他会话文件。
        has_multiple_hardlinks(meta)
    } else {
        policy.is_sensitive_inode(meta)
    }
}

fn validate_single_upload_path(
    policy: &PathPolicy,
    data_dir: &Path,
    owner_id: &str,
    raw: &str,
) -> Result<String, WorkspaceError> {
    if raw.trim().is_empty() || raw.bytes().any(|b| b == 0) {
        return Err(WorkspaceError::InvalidPath("文件路径无效".into()));
    }
    if !is_absolute_path_str(raw) {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：DOM.setFileInputFiles 仅允许绝对路径".into(),
        ));
    }
    let joined = expand_tilde_path(raw)?;
    let lexical = lexical_normalize(&joined);
    if is_path_blocked_for_owner(policy, &joined, data_dir, Some(owner_id), false)
        || is_path_blocked_for_owner(policy, &lexical, data_dir, Some(owner_id), false)
    {
        return Err(WorkspaceError::InvalidPath(
            "禁止上传 Hub 内部运行态文件或他会话输出文件".into(),
        ));
    }
    let canon = joined
        .canonicalize()
        .map_err(|_| WorkspaceError::InvalidPath(format!("文件不存在或无法访问: {raw}")))?;
    let Some(canon_str) = canon.to_str() else {
        return Err(WorkspaceError::InvalidPath("拒绝非 UTF-8 文件路径".into()));
    };
    if is_path_blocked_for_owner(policy, &canon, data_dir, Some(owner_id), false) {
        return Err(WorkspaceError::InvalidPath(
            "禁止上传 Hub 内部运行态文件或他会话输出文件".into(),
        ));
    }
    let meta = std::fs::symlink_metadata(&canon)
        .map_err(|_| WorkspaceError::InvalidPath(format!("文件不存在或无法访问: {raw}")))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(WorkspaceError::InvalidPath(format!(
            "路径不是普通文件: {raw}"
        )));
    }
    if is_upload_meta_blocked(policy, &canon, data_dir, Some(owner_id), &meta) {
        return Err(WorkspaceError::InvalidPath(
            "禁止上传 Hub 内部运行态文件或他会话输出文件".into(),
        ));
    }
    Ok(strip_verbatim_prefix(canon_str))
}

/// 校验经 CDP `DOM.setFileInputFiles` 传入的绝对文件路径（允许空列表清空文件选择，复用 `PathPolicy` 并隔离 `browser-output`）。
pub(in crate::workspace) fn validate_absolute_file_input_paths(
    data_dir: &Path,
    owner_id: &str,
    raw_paths: &[String],
) -> Result<Vec<String>, WorkspaceError> {
    if raw_paths.is_empty() {
        return Ok(Vec::new());
    }
    if raw_paths.len() > MAX_UPLOAD_FILES {
        return Err(WorkspaceError::InvalidPath(format!(
            "单次最多上传 {MAX_UPLOAD_FILES} 个文件"
        )));
    }
    let policy = PathPolicy::new(data_dir);
    raw_paths
        .iter()
        .map(|raw| validate_single_upload_path(&policy, data_dir, owner_id, raw))
        .collect()
}
