//! 全机只读文件预览路径工具：已配对用户可自由浏览宿主机任意用户文件，仅屏蔽 Hub 自身内部运行态与密钥目录。

#[cfg(unix)]
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::fs_util::same_file_identity;
use crate::workspace::traits::WorkspaceError;

#[path = "external_inode_scan.rs"]
mod inode_scan;
#[path = "external_path_norm.rs"]
mod path_norm;
#[cfg(unix)]
use inode_scan::scan_sensitive_inodes;
use inode_scan::{collect_electron_user_data_roots, push_root_variants};
pub(in crate::workspace) use path_norm::{
    apply_no_follow_nonblock, is_windows_parent_dir_segment, path_starts_with_safe,
};
pub use path_norm::{is_absolute_path_str, normalize_display_path, strip_verbatim_prefix};
#[cfg(test)]
use path_norm::{
    is_absolute_path_str_for_platform, lexical_normalize_for_policy, path_starts_with_mode,
};

/// 桌面端 Electron `userData` 目录环境变量覆盖键（与 Electron 主进程及 `storage_hygiene` 保持单一真源）。
pub const ELECTRON_USER_DATA_ENV: &str = "MESHAGENT_APP_DATA_DIR";

/// Hub 数据目录下受整体保护的内部子目录清单（路径策略与硬链接 inode 扫描共用单一真源）。
const SENSITIVE_SUBDIRS: &[&str] = &[
    "secrets",
    "runtime",
    "attachments",
    "browser-output",
    "browser-profile",
];

/// 展开 `~` / `~/` 前缀为宿主机用户主目录（`~\` 仅在 Windows 下展开，避免误伤 Unix 合法相对文件名）。
pub fn expand_tilde_path(raw: &str) -> Result<PathBuf, WorkspaceError> {
    if raw == "~" {
        return home_dir();
    }
    let rest = raw
        .strip_prefix("~/")
        .or_else(|| cfg!(windows).then(|| raw.strip_prefix("~\\")).flatten());
    if let Some(rel) = rest {
        let home = home_dir()?;
        return Ok(join_slash_segments(&home, rel));
    }
    Ok(PathBuf::from(strip_verbatim_prefix(raw)))
}

pub(super) fn home_dir() -> Result<PathBuf, WorkspaceError> {
    crate::util::home_dir().ok_or_else(|| WorkspaceError::InvalidPath("无法确定用户主目录".into()))
}

fn join_slash_segments(base: &Path, rel: &str) -> PathBuf {
    let parts = if cfg!(windows) {
        rel.split(['/', '\\']).collect::<Vec<_>>()
    } else {
        rel.split('/').collect::<Vec<_>>()
    };
    parts
        .into_iter()
        .filter(|seg| !seg.is_empty())
        .fold(base.to_path_buf(), |acc, seg| acc.join(seg))
}

pub(in crate::workspace) fn lexical_normalize(path: &Path) -> PathBuf {
    path_norm::lexical_normalize_for_policy(path, cfg!(windows))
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

/// Hub 内部状态与桌面端 Electron `userData` 路径过滤：完全放开宿主机普通业务文件（含 `.env`、点目录与外部路径），
/// 仅屏蔽 MeshAgent Hub 自身 `data_dir` 运行态/数据库/令牌目录及 Electron `userData`（含 `hubs-v4.json`、`DevToolsActivePort`、浏览器 Cookie）。
pub struct PathPolicy {
    data_roots: Vec<PathBuf>,
    electron_user_data_roots: Vec<PathBuf>,
}

impl PathPolicy {
    pub fn new(data_dir: &Path) -> Self {
        let mut data_roots = Vec::new();
        push_root_variants(&mut data_roots, data_dir);
        let env_override = std::env::var_os(ELECTRON_USER_DATA_ENV);
        let home = crate::util::home_dir();
        let xdg = std::env::var_os("XDG_CONFIG_HOME");
        let appdata = std::env::var_os("APPDATA");
        let electron_user_data_roots = collect_electron_user_data_roots(
            env_override.as_deref(),
            home.as_deref(),
            xdg.as_deref(),
            appdata.as_deref(),
            std::env::consts::OS,
        );
        Self {
            data_roots,
            electron_user_data_roots,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_electron_roots(data_dir: &Path, electron_roots: &[PathBuf]) -> Self {
        let mut data_roots = Vec::new();
        push_root_variants(&mut data_roots, data_dir);
        let mut electron_user_data_roots = Vec::new();
        for root in electron_roots {
            push_root_variants(&mut electron_user_data_roots, root);
        }
        Self {
            data_roots,
            electron_user_data_roots,
        }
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
            || self
                .electron_user_data_roots
                .iter()
                .any(|root| path_starts_with_safe(&normalized, root))
    }

    /// 批量校验一批 Unix `(dev, ino)` 是否指向 Hub 数据目录敏感文件或 Electron `userData` 文件；
    /// 仅遍历受保护目录一遍，超预算或读取失败时 fail-closed 返回全部候选。
    #[cfg(unix)]
    pub(in crate::workspace) fn find_sensitive_inodes(
        &self,
        targets: &[(u64, u64)],
    ) -> HashSet<(u64, u64)> {
        scan_sensitive_inodes(&self.data_roots, &self.electron_user_data_roots, targets)
    }

    /// 校验已获取元数据的普通文件是否通过 Unix 硬链接（`nlink > 1`）指向 Hub 数据目录或 Electron `userData` 敏感文件。
    pub fn is_sensitive_inode(&self, meta: &Metadata) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if (self.data_roots.is_empty() && self.electron_user_data_roots.is_empty())
                || !meta.is_file()
                || meta.nlink() <= 1
            {
                return false;
            }
            !self
                .find_sensitive_inodes(&[(meta.dev(), meta.ino())])
                .is_empty()
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            false
        }
    }

    /// 结合路径规则与底层 inode 身份校验目标文件是否属于受保护的 Hub 内部状态或 Electron `userData`（同步拦截硬链接窃密）。
    pub fn is_sensitive_file(&self, target_path: &Path) -> bool {
        if self.is_sensitive(target_path) {
            return true;
        }
        if self.data_roots.is_empty() && self.electron_user_data_roots.is_empty() {
            return false;
        }
        let Ok(meta) = fs::symlink_metadata(target_path) else {
            return false;
        };
        !meta.file_type().is_symlink() && meta.is_file() && self.is_sensitive_inode(&meta)
    }

    /// 校验工作区相对路径 `rel` 逐级父目录与末级文件均无软链越界且不命中敏感路径（不做单文件 inode 扫描，供批量扫描调用方复用）。
    pub(in crate::workspace) fn verify_confined_regular_file_fast(
        &self,
        canon_root: &Path,
        rel: &str,
    ) -> io::Result<Metadata> {
        let segments = parse_confined_rel_segments(rel)?;
        let plan = self.inspect_confined_segments(canon_root, &segments, true)?;
        Ok(plan.before)
    }

    /// 以 `O_NOFOLLOW | O_NONBLOCK` 在受控目录 `canon_root` 内按已拆分的路径段安全打开普通文件，
    /// 复核逐级父目录、`(dev, ino)`、根边界与硬链接策略（供 `external_files`、`file_search` 与 `web_upload` 共用单一实现）。
    pub(in crate::workspace) fn open_confined_segments(
        &self,
        canon_root: &Path,
        segments: &[OsString],
        opts: ConfinedOpenOpts<'_>,
    ) -> io::Result<(File, Metadata)> {
        let plan = self.inspect_confined_segments(canon_root, segments, opts.check_policy)?;
        if opts.require_single_hardlink {
            crate::fs_util::verify_single_hardlink(&plan.before, &plan.abs)?;
        }
        let mut options = OpenOptions::new();
        options.read(true);
        apply_no_follow_nonblock(&mut options);
        let file = options.open(&plan.abs)?;
        let after = file.metadata()?;
        if !after.is_file() || !same_file_identity(&plan.before, &after) {
            return Err(invalid("打开期间目标文件身份发生变化"));
        }
        if opts.require_single_hardlink {
            crate::fs_util::verify_single_hardlink(&after, &plan.abs)?;
        }
        if opts.check_policy && self.is_sensitive_inode_with_cache(&after, opts.safe_inodes) {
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
        if !path_starts_with_safe(&after_canon, canon_root)
            || (opts.check_policy && self.is_sensitive(&after_canon))
        {
            return Err(denied("目标文件越出工作区边界或命中敏感策略"));
        }
        if !same_file_identity(&fs::metadata(&after_canon)?, &after) {
            return Err(invalid("打开后规范路径身份不匹配"));
        }
        Ok((file, after))
    }

    fn is_sensitive_inode_with_cache(
        &self,
        meta: &Metadata,
        safe_inodes: Option<&HashSet<(u64, u64)>>,
    ) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if !meta.is_file() || meta.nlink() <= 1 {
                return false;
            }
            if safe_inodes.is_some_and(|set| set.contains(&(meta.dev(), meta.ino()))) {
                return false;
            }
            self.is_sensitive_inode(meta)
        }
        #[cfg(not(unix))]
        {
            let _ = (meta, safe_inodes);
            false
        }
    }

    /// 以 `O_NOFOLLOW` 安全打开严格限定在 `canon_root` 内的普通文件，并校验逐级父目录、`(dev, ino)`、根边界与硬链接策略，消除 TOCTOU 软链绕过。
    pub fn open_confined_regular_file(
        &self,
        canon_root: &Path,
        rel: &str,
    ) -> io::Result<(File, Metadata)> {
        let segments = parse_confined_rel_segments(rel)?;
        self.open_confined_segments(canon_root, &segments, ConfinedOpenOpts::default())
    }

    /// 复用批量预扫确认安全的硬链接 inode 集合以 `O_NOFOLLOW` 打开受控普通文件，避免正文搜索重复全盘扫描。
    pub(in crate::workspace) fn open_confined_regular_file_with_safe_inodes(
        &self,
        canon_root: &Path,
        rel: &str,
        safe_inodes: &HashSet<(u64, u64)>,
    ) -> io::Result<(File, Metadata)> {
        let segments = parse_confined_rel_segments(rel)?;
        self.open_confined_segments(
            canon_root,
            &segments,
            ConfinedOpenOpts {
                check_policy: true,
                require_single_hardlink: false,
                safe_inodes: Some(safe_inodes),
            },
        )
    }

    fn inspect_confined_segments(
        &self,
        canon_root: &Path,
        segments: &[OsString],
        check_policy: bool,
    ) -> io::Result<ConfinedFilePlan> {
        if segments.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "无效相对路径"));
        }
        let root_meta = fs::symlink_metadata(canon_root)?;
        if root_meta.file_type().is_symlink()
            || !root_meta.is_dir()
            || (check_policy && self.is_sensitive(canon_root))
        {
            return Err(denied("工作区根目录无效或受保护"));
        }
        let mut ancestors = Vec::with_capacity(segments.len());
        let mut cur = canon_root.to_path_buf();
        ancestors.push((cur.clone(), root_meta));
        for dir_seg in &segments[..segments.len() - 1] {
            cur.push(dir_seg);
            if check_policy && self.is_sensitive(&cur) {
                return Err(denied("父目录命中敏感策略"));
            }
            let meta = fs::symlink_metadata(&cur)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(invalid("拒绝穿越符号链接或非目录父路径"));
            }
            ancestors.push((cur.clone(), meta));
        }
        let abs = cur.join(&segments[segments.len() - 1]);
        if check_policy && self.is_sensitive(&abs) {
            return Err(denied("目标文件命中敏感策略"));
        }
        let before = fs::symlink_metadata(&abs)?;
        if before.file_type().is_symlink() || !before.is_file() {
            return Err(invalid("目标为符号链接或非普通文件"));
        }
        let canon = fs::canonicalize(&abs)?;
        if !path_starts_with_safe(&canon, canon_root) || (check_policy && self.is_sensitive(&canon))
        {
            return Err(denied("目标文件越出工作区边界或命中敏感策略"));
        }
        Ok(ConfinedFilePlan {
            ancestors,
            abs,
            before,
        })
    }
}

#[derive(Clone, Copy)]
pub(in crate::workspace) struct ConfinedOpenOpts<'a> {
    pub(in crate::workspace) check_policy: bool,
    pub(in crate::workspace) require_single_hardlink: bool,
    pub(in crate::workspace) safe_inodes: Option<&'a HashSet<(u64, u64)>>,
}

impl Default for ConfinedOpenOpts<'_> {
    fn default() -> Self {
        Self {
            check_policy: true,
            require_single_hardlink: false,
            safe_inodes: None,
        }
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
