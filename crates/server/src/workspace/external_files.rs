//! 全机只读文件预览路径工具：已配对用户可自由浏览宿主机任意用户文件，仅屏蔽 Hub 自身内部运行态与密钥目录。

use std::path::{Component, Path, PathBuf};

use crate::workspace::traits::WorkspaceError;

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

/// 会话目录内仅展示 `workspace` 工作文件，隐藏 Hub 内部交接与驱动元数据文件。
fn is_sensitive_session_internal(path: &Path, data: &Path) -> bool {
    let sessions = data.join("sessions");
    if !path_starts_with_safe(path, &sessions) {
        return false;
    }
    let subdir = path.components().nth(sessions.components().count() + 1);
    !subdir.is_some_and(|part| {
        if cfg!(any(target_os = "macos", target_os = "windows")) {
            part.as_os_str().eq_ignore_ascii_case("workspace")
        } else {
            part.as_os_str() == "workspace"
        }
    })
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
}

fn is_hub_internal_under(target_path: &Path, data_root: &Path) -> bool {
    for sub in [
        "secrets",
        "runtime",
        "browser-profile",
        "browser-output",
        "attachments",
    ] {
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
