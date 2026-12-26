//! 全机只读文件预览路径工具：已配对用户可自由浏览宿主机任意用户文件，仅屏蔽 Hub 自身内部运行态与密钥目录。

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::fs_util::{apply_no_follow, same_file_identity};
use crate::workspace::traits::WorkspaceError;

/// 硬链接敏感 inode 扫描单次遍历上限（超出后按 fail-closed 拦截，避免深层目录放大延迟或漏检）。
const MAX_SENSITIVE_INODE_SCAN: usize = 20_000;

/// Hub 数据目录下受整体保护的内部子目录清单（路径策略与硬链接 inode 扫描共用单一真源）。
const SENSITIVE_SUBDIRS: &[&str] = &[
    "secrets",
    "runtime",
    "attachments",
    "browser-output",
    "browser-profile",
];

/// 判断请求路径是否为宿主机绝对路径（含 Windows `\\?\` 前缀）或 `~/` 主目录路径。
pub fn is_absolute_path_str(s: &str) -> bool {
    if s.starts_with('/') || s.starts_with('\\') || s.starts_with("~/") || s.starts_with("~\\") {
        return true;
    }
    let clean = strip_verbatim_prefix(s);
    let bytes = clean.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

/// 剥离 Windows 扩展长度前缀（`\\?\UNC\`、`//?/UNC/`、`\\?\`、`//?/`），保留原始分隔符。
pub fn strip_verbatim_prefix(raw: &str) -> String {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(unc) = raw.strip_prefix("//?/UNC/") {
        format!("//{unc}")
    } else if let Some(rest) = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix("//?/"))
    {
        rest.to_owned()
    } else {
        raw.to_owned()
    }
}

/// 将宿主机路径统一转换为 `/` 分隔并剥离 Windows `\\?\` / `//?/` 扩展长度前缀。
pub fn normalize_display_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    strip_verbatim_prefix(&raw)
}

/// 展开 `~` / `~/` 前缀为宿主机用户主目录。
pub fn expand_tilde_path(raw: &str) -> Result<PathBuf, WorkspaceError> {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        let home = home_dir()?;
        return Ok(join_slash_segments(&home, rest));
    }
    Ok(PathBuf::from(strip_verbatim_prefix(raw)))
}

pub(super) fn home_dir() -> Result<PathBuf, WorkspaceError> {
    crate::util::home_dir().ok_or_else(|| WorkspaceError::InvalidPath("无法确定用户主目录".into()))
}

fn join_slash_segments(base: &Path, rel: &str) -> PathBuf {
    rel.split(['/', '\\'])
        .filter(|seg| !seg.is_empty())
        .fold(base.to_path_buf(), |acc, seg| acc.join(seg))
}

/// 词法归一化路径：剥离扩展长度前缀并折叠 `.`、多余分隔符与 `..`（绝不触碰文件系统）；
/// Windows 模式下额外剥离每段 NTFS ADS（如 `::$DATA`）以及尾随 `.` 与 ASCII 空格（如 `browser-profile.`、`.. `）。
fn lexical_normalize_for_policy(path: &Path, strip_win_trailing: bool) -> PathBuf {
    let stripped = strip_verbatim_prefix(&path.to_string_lossy());
    let source = if strip_win_trailing {
        stripped.replace('\\', "/")
    } else {
        stripped
    };
    let mut out = PathBuf::new();
    let mut has_root = false;
    let mut normal_depth = 0usize;
    let pop_parent = |out: &mut PathBuf, normal_depth: &mut usize, has_root: bool| {
        if *normal_depth > 0 {
            out.pop();
            *normal_depth -= 1;
        } else if !has_root {
            out.push("..");
        }
    };
    for comp in Path::new(&source).components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => {
                has_root = true;
                out.push(comp.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => pop_parent(&mut out, &mut normal_depth, has_root),
            Component::Normal(seg) => {
                if strip_win_trailing && let Some(s) = seg.to_str() {
                    let is_drive = out.as_os_str().is_empty()
                        && s.len() == 2
                        && s.as_bytes()[0].is_ascii_alphabetic()
                        && s.as_bytes()[1] == b':';
                    if !is_drive {
                        let base = s.split(':').next().unwrap_or(s);
                        let no_space = base.trim_end_matches(' ');
                        if no_space == "." {
                            continue;
                        }
                        if no_space == ".." {
                            pop_parent(&mut out, &mut normal_depth, has_root);
                            continue;
                        }
                        let trimmed = no_space.trim_end_matches(['.', ' ']);
                        if !trimmed.is_empty() {
                            out.push(trimmed);
                            normal_depth += 1;
                            continue;
                        }
                    }
                }
                out.push(seg);
                normal_depth += 1;
            }
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

pub(in crate::workspace) fn lexical_normalize(path: &Path) -> PathBuf {
    lexical_normalize_for_policy(path, cfg!(windows))
}

/// 跨大小写不敏感文件系统（macOS/Windows）安全的路径前缀判断。
pub(in crate::workspace) fn path_starts_with_safe(path: &Path, prefix: &Path) -> bool {
    let p = normalize_display_path(path);
    let pre = normalize_display_path(prefix);
    let pre = pre.trim_end_matches('/');
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        let pl = p.to_ascii_lowercase();
        let prel = pre.to_ascii_lowercase();
        pl == prel || pl.starts_with(&format!("{prel}/"))
    } else {
        p == pre || p.starts_with(&format!("{pre}/"))
    }
}

fn is_workspace_segment(name: &std::ffi::OsStr) -> bool {
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        name.eq_ignore_ascii_case("workspace")
    } else {
        name == "workspace"
    }
}

/// 会话目录内仅展示 `workspace` 工作文件，隐藏 Hub 内部交接与驱动元数据文件。
fn is_sensitive_session_internal(path: &Path, data: &Path) -> bool {
    let sessions = data.join("sessions");
    if !path_starts_with_safe(path, &sessions) {
        return false;
    }
    let subdir = path.components().nth(sessions.components().count() + 1);
    !subdir.is_some_and(|part| is_workspace_segment(part.as_os_str()))
}

/// Hub 内部状态路径过滤：完全放开已配对用户宿主机上的全部业务文件（含 `.env`、点目录与外部路径），
/// 仅屏蔽 MeshAgent Hub 自身 `data_dir` 下的运行态锁文件、数据库与令牌目录。
pub struct PathPolicy {
    data_roots: Vec<PathBuf>,
}

impl PathPolicy {
    pub fn new(data_dir: &Path) -> Self {
        let mut data_roots = Vec::new();
        if !data_dir.as_os_str().is_empty() {
            if let Ok(canon) = std::fs::canonicalize(data_dir) {
                data_roots.push(lexical_normalize(&canon));
            }
            let raw = lexical_normalize(data_dir);
            if !data_roots.iter().any(|existing| existing == &raw) {
                data_roots.push(raw);
            }
        }
        Self { data_roots }
    }

    /// 判断给定目录是否与 Hub `data_dir` 重叠（互为前缀或相同目录）。
    pub(in crate::workspace) fn overlaps_data_dir(&self, dir: &Path) -> bool {
        if self.data_roots.is_empty() {
            return false;
        }
        let mut candidates = vec![lexical_normalize(dir)];
        if let Ok(canon) = std::fs::canonicalize(dir) {
            let norm = lexical_normalize(&canon);
            if !candidates.iter().any(|existing| existing == &norm) {
                candidates.push(norm);
            }
        }
        self.data_roots.iter().any(|data_root| {
            candidates.iter().any(|dir_norm| {
                path_starts_with_safe(dir_norm, data_root)
                    || path_starts_with_safe(data_root, dir_norm)
            })
        })
    }

    pub fn is_sensitive(&self, target_path: &Path) -> bool {
        if target_path.to_str().is_none() {
            return true;
        }
        let normalized = lexical_normalize(target_path);
        self.data_roots
            .iter()
            .any(|root| is_hub_internal_under(&normalized, root))
    }

    /// 校验已获取元数据的普通文件是否通过 Unix 硬链接（`nlink > 1`）指向 Hub 数据目录内的受保护敏感文件。
    pub fn is_sensitive_inode(&self, meta: &Metadata) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if self.data_roots.is_empty() || !meta.is_file() || meta.nlink() <= 1 {
                return false;
            }
            let target = (meta.dev(), meta.ino());
            let mut seen_dirs = HashSet::new();
            let mut budget = MAX_SENSITIVE_INODE_SCAN;
            self.data_roots.iter().any(|root| {
                matches_sensitive_inode_under(root, target, &mut seen_dirs, &mut budget)
            })
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            false
        }
    }

    /// 结合路径规则与底层 inode 身份校验目标文件是否属于受保护的 Hub 内部状态（同步拦截硬链接窃密）。
    pub fn is_sensitive_file(&self, target_path: &Path) -> bool {
        if self.is_sensitive(target_path) {
            return true;
        }
        if self.data_roots.is_empty() {
            return false;
        }
        let Ok(meta) = fs::symlink_metadata(target_path) else {
            return false;
        };
        !meta.file_type().is_symlink() && meta.is_file() && self.is_sensitive_inode(&meta)
    }

    /// 校验工作区相对路径 `rel` 逐级父目录与末级文件均无软链越界且不命中敏感路径或敏感硬链接 inode。
    pub(crate) fn verify_confined_regular_file(
        &self,
        canon_root: &Path,
        rel: &str,
    ) -> io::Result<Metadata> {
        let plan = self.inspect_confined_regular_file(canon_root, rel)?;
        if self.is_sensitive_inode(&plan.before) {
            return Err(denied("受保护的敏感凭据硬链接路径"));
        }
        Ok(plan.before)
    }

    /// 以 `O_NOFOLLOW` 安全打开严格限定在 `canon_root` 内的普通文件，并校验逐级父目录、`(dev, ino)`、根边界与硬链接策略，消除 TOCTOU 软链绕过。
    pub fn open_confined_regular_file(
        &self,
        canon_root: &Path,
        rel: &str,
    ) -> io::Result<(File, Metadata)> {
        let plan = self.inspect_confined_regular_file(canon_root, rel)?;
        let mut options = OpenOptions::new();
        options.read(true);
        apply_no_follow(&mut options);
        let file = options.open(&plan.abs)?;
        let after = file.metadata()?;
        if !after.is_file() || !same_file_identity(&plan.before, &after) {
            return Err(invalid("打开期间目标文件身份发生变化"));
        }
        if self.is_sensitive_inode(&after) {
            return Err(denied("受保护的敏感凭据硬链接路径"));
        }
        // 打开后复核每一级祖先目录、末级 lstat 与规范路径均未发生软链替换或越界。
        for (anc_path, prev_meta) in &plan.ancestors {
            let cur_meta = fs::symlink_metadata(anc_path)?;
            if cur_meta.file_type().is_symlink()
                || !cur_meta.is_dir()
                || !same_file_identity(prev_meta, &cur_meta)
            {
                return Err(invalid("打开期间父目录结构发生变化"));
            }
        }
        let after_lstat = fs::symlink_metadata(&plan.abs)?;
        if after_lstat.file_type().is_symlink()
            || !after_lstat.is_file()
            || !same_file_identity(&after_lstat, &after)
        {
            return Err(invalid("打开期间目标文件已被替换"));
        }
        let after_canon = fs::canonicalize(&plan.abs)?;
        if !path_starts_with_safe(&after_canon, canon_root) || self.is_sensitive(&after_canon) {
            return Err(denied("目标文件越出工作区边界或命中敏感策略"));
        }
        if !same_file_identity(&fs::metadata(&after_canon)?, &after) {
            return Err(invalid("打开后规范路径身份不匹配"));
        }
        Ok((file, after))
    }

    fn inspect_confined_regular_file(
        &self,
        canon_root: &Path,
        rel: &str,
    ) -> io::Result<ConfinedFilePlan> {
        let segments = parse_confined_rel_segments(rel)?;
        let root_meta = fs::symlink_metadata(canon_root)?;
        if root_meta.file_type().is_symlink()
            || !root_meta.is_dir()
            || self.is_sensitive(canon_root)
        {
            return Err(denied("工作区根目录无效或受保护"));
        }
        let mut ancestors = Vec::with_capacity(segments.len());
        let mut cur = canon_root.to_path_buf();
        ancestors.push((cur.clone(), root_meta));
        for dir_seg in &segments[..segments.len() - 1] {
            cur.push(dir_seg);
            if self.is_sensitive(&cur) {
                return Err(denied("父目录命中敏感策略"));
            }
            let meta = fs::symlink_metadata(&cur)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(invalid("拒绝穿越符号链接或非目录父路径"));
            }
            ancestors.push((cur.clone(), meta));
        }
        let abs = cur.join(&segments[segments.len() - 1]);
        if self.is_sensitive(&abs) {
            return Err(denied("目标文件命中敏感策略"));
        }
        let before = fs::symlink_metadata(&abs)?;
        if before.file_type().is_symlink() || !before.is_file() {
            return Err(invalid("目标为符号链接或非普通文件"));
        }
        let canon = fs::canonicalize(&abs)?;
        if !path_starts_with_safe(&canon, canon_root) || self.is_sensitive(&canon) {
            return Err(denied("目标文件越出工作区边界或命中敏感策略"));
        }
        Ok(ConfinedFilePlan {
            ancestors,
            abs,
            before,
        })
    }
}

struct ConfinedFilePlan {
    ancestors: Vec<(PathBuf, Metadata)>,
    abs: PathBuf,
    before: Metadata,
}

fn denied(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, msg)
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn parse_confined_rel_segments(rel: &str) -> io::Result<Vec<OsString>> {
    if rel.is_empty() || rel.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "无效相对路径"));
    }
    let mut segments = Vec::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => segments.push(seg.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "禁止越界路径"));
            }
        }
    }
    if segments.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "无效相对路径"));
    }
    Ok(segments)
}

#[cfg(unix)]
fn matches_sensitive_inode_under(
    data_root: &Path,
    target: (u64, u64),
    seen_dirs: &mut HashSet<(u64, u64)>,
    budget: &mut usize,
) -> bool {
    use std::os::unix::fs::MetadataExt as _;

    let root_meta = match fs::metadata(data_root) {
        Ok(m) if m.is_dir() => m,
        Ok(_) => return false,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    if !seen_dirs.insert((root_meta.dev(), root_meta.ino())) {
        return false;
    }
    let Ok(root_entries) = fs::read_dir(data_root) else {
        return true;
    };
    for entry in root_entries {
        let Ok(entry) = entry else { return true };
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path)
            && !meta.file_type().is_symlink()
            && meta.is_file()
            && is_hub_internal_under(&path, data_root)
            && (meta.dev(), meta.ino()) == target
        {
            return true;
        }
    }

    let mut stack = Vec::new();
    for sub in SENSITIVE_SUBDIRS {
        let dir = data_root.join(sub);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => stack.push(dir),
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return true,
        }
    }
    if collect_sensitive_session_entries(&data_root.join("sessions"), target, &mut stack) {
        return true;
    }

    stack.reverse();
    while let Some(dir) = stack.pop() {
        let Ok(dm) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if dm.file_type().is_symlink() || !dm.is_dir() || !seen_dirs.insert((dm.dev(), dm.ino())) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            return true;
        };
        for entry in entries {
            if *budget == 0 {
                return true;
            }
            *budget -= 1;
            let Ok(entry) = entry else { return true };
            let path = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&path)
                && !meta.file_type().is_symlink()
            {
                if meta.is_file() && (meta.dev(), meta.ino()) == target {
                    return true;
                } else if meta.is_dir() {
                    stack.push(path);
                }
            }
        }
    }
    false
}

#[cfg(unix)]
fn collect_sensitive_session_entries(
    sessions_dir: &Path,
    target: (u64, u64),
    stack: &mut Vec<PathBuf>,
) -> bool {
    use std::os::unix::fs::MetadataExt as _;

    match fs::symlink_metadata(sessions_dir) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
        Ok(_) => return false,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    }
    let Ok(sess_entries) = fs::read_dir(sessions_dir) else {
        return true;
    };
    for entry in sess_entries {
        let Ok(entry) = entry else { return true };
        let sess_path = entry.path();
        let Ok(sm) = fs::symlink_metadata(&sess_path) else {
            continue;
        };
        if sm.file_type().is_symlink() {
            continue;
        }
        if sm.is_file() {
            if (sm.dev(), sm.ino()) == target {
                return true;
            }
            continue;
        }
        if !sm.is_dir() {
            continue;
        }
        let Ok(children) = fs::read_dir(&sess_path) else {
            return true;
        };
        for child in children {
            let Ok(child) = child else { return true };
            if is_workspace_segment(&child.file_name()) {
                continue;
            }
            let child_path = child.path();
            if let Ok(cm) = fs::symlink_metadata(&child_path)
                && !cm.file_type().is_symlink()
            {
                if cm.is_file() && (cm.dev(), cm.ino()) == target {
                    return true;
                } else if cm.is_dir() {
                    stack.push(child_path);
                }
            }
        }
    }
    false
}

fn is_hub_internal_under(target_path: &Path, data_root: &Path) -> bool {
    for sub in SENSITIVE_SUBDIRS {
        if path_starts_with_safe(target_path, &data_root.join(sub)) {
            return true;
        }
    }
    if is_sensitive_session_internal(target_path, data_root) {
        return true;
    }
    if path_starts_with_safe(target_path, data_root)
        && let Some(name) = target_path.file_name().and_then(|n| n.to_str())
    {
        let lower = name.to_ascii_lowercase();
        let is_top_level = target_path.components().count() == data_root.components().count() + 1;
        if is_top_level
            && lower.starts_with('.')
            && (lower.ends_with(".tmp")
                || lower.starts_with(".server.")
                || lower.starts_with(".pairing.")
                || lower.starts_with(".hub.")
                || lower.starts_with(".mesh."))
        {
            return true;
        }
        return lower.ends_with(".db")
            || lower.ends_with(".db-wal")
            || lower.ends_with(".db-shm")
            || lower.ends_with(".db-journal")
            || lower.ends_with(".key")
            || lower.ends_with(".token")
            || lower == crate::fs_util::HUB_LOCK_FILE
            || lower == "server.json"
            || lower == "pairing.code"
            || lower == "server.log"
            || lower.starts_with("server.log.");
    }
    false
}

#[cfg(test)]
pub(crate) fn is_sensitive_path(path: &Path, data_dir: &Path) -> bool {
    PathPolicy::new(data_dir).is_sensitive(path)
}

#[cfg(test)]
#[path = "external_files_tests.rs"]
mod tests;
