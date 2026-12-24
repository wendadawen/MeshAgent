//! 只读文件预览安全策略：向已配对用户放开宿主机普通文件，硬拦截敏感凭据、私钥与 Hub 内部状态文件。

use std::path::{Path, PathBuf};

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

fn join_segments(base: &Path, segments: &[&str]) -> PathBuf {
    segments
        .iter()
        .filter(|seg| !seg.is_empty())
        .fold(base.to_path_buf(), |acc, seg| acc.join(seg))
}

fn join_slash_segments(base: &Path, rel: &str) -> PathBuf {
    rel.split(['/', '\\'])
        .filter(|seg| !seg.is_empty())
        .fold(base.to_path_buf(), |acc, seg| acc.join(seg))
}

fn to_slash_string(path: &Path) -> String {
    normalize_display_path(path)
}

fn same_normalized_path(a: &Path, b: &Path) -> bool {
    let sa = normalize_display_path(a);
    let sb = normalize_display_path(b);
    let sa = sa.trim_end_matches('/');
    let sb = sb.trim_end_matches('/');
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        sa.eq_ignore_ascii_case(sb)
    } else {
        sa == sb
    }
}

/// 跨大小写不敏感文件系统（macOS/Windows）安全的路径前缀判断。
fn path_starts_with_safe(path: &Path, prefix: &Path) -> bool {
    let p = to_slash_string(path);
    let pre = to_slash_string(prefix);
    let pre = pre.trim_end_matches('/');
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        let pl = p.to_ascii_lowercase();
        let prel = pre.to_ascii_lowercase();
        pl == prel || pl.starts_with(&format!("{prel}/"))
    } else {
        p == pre || p.starts_with(&format!("{pre}/"))
    }
}

const BLOCKED_HOME_DIRS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".cargo",
    ".terraform.d",
    ".codex",
    ".claude",
    ".gemini",
    ".cursor",
    ".config/gh",
    ".config/gcloud",
    ".config/meshagent",
    ".local/share/meshagent",
    ".meshagent",
    "Library/Keychains",
    "Library/Messages",
    "Library/Mail",
    "Library/Cookies",
    "Library/Application Support",
];

/// Agent 目录内不含凭据的产物与技能子目录（按路径段构造以兼容 Windows `\\?\` 前缀，仍受敏感文件名/私钥后缀拦截保护）。
const SAFE_AGENT_SUBDIRS: &[&[&str]] = &[
    &[".gemini", "antigravity-cli", "brain"],
    &[".gemini", "config", "skills"],
    &[".claude", "plans"],
    &[".claude", "skills"],
    &[".claude", "commands"],
    &[".cursor", "plans"],
    &[".cursor", "skills"],
    &[".codex", "plans"],
    &[".codex", "skills"],
];

const BLOCKED_HOME_FILES: &[&str] = &[
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".pypirc",
    ".bash_history",
    ".zsh_history",
    ".bashrc",
    ".zshrc",
    ".profile",
    ".bash_profile",
    ".zprofile",
    ".claude.json",
    ".codex/config.toml",
    ".cargo/credentials",
    ".cargo/credentials.toml",
];

/// 会话目录内只展示工作文件，交接记录由会话接口单独提供。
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

/// 同一批目录、搜索或 Git 查询共用已核实的策略根；构造时需要访问文件系统。
pub struct PathPolicy {
    data: Option<PathBuf>,
    private_dirs: Vec<PathBuf>,
    private_files: Vec<PathBuf>,
    artifacts: Vec<PathBuf>,
    logical_artifacts: Vec<PathBuf>,
}

impl PathPolicy {
    pub fn new(data_dir: &Path) -> Self {
        Self::build(data_dir, home_dir().ok())
    }

    #[cfg(test)]
    pub(crate) fn with_home_for_test(data_dir: &Path, home: &Path) -> Self {
        Self::build(data_dir, Some(home.to_path_buf()))
    }

    fn build(data_dir: &Path, raw_home: Option<PathBuf>) -> Self {
        let data = (!data_dir.as_os_str().is_empty())
            .then(|| std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_owned()));
        let mut homes: Vec<PathBuf> = Vec::new();
        if let Some(h) = raw_home {
            if let Ok(canon_h) = std::fs::canonicalize(&h) {
                homes.push(canon_h);
            }
            if !homes
                .iter()
                .any(|existing| same_normalized_path(existing, &h))
            {
                homes.push(h);
            }
        }
        let slash_roots = |names: &[&str]| -> Vec<PathBuf> {
            homes
                .iter()
                .flat_map(|home| {
                    names
                        .iter()
                        .map(move |name| join_slash_segments(home, name))
                })
                .collect()
        };
        let logical_artifacts: Vec<PathBuf> = homes
            .iter()
            .flat_map(|home| {
                SAFE_AGENT_SUBDIRS
                    .iter()
                    .map(move |segs| join_segments(home, segs))
            })
            .collect();
        let mut artifacts: Vec<PathBuf> = Vec::new();
        for root in &logical_artifacts {
            if let Ok(real) = std::fs::canonicalize(root)
                && same_normalized_path(&real, root)
                && !artifacts
                    .iter()
                    .any(|existing| same_normalized_path(existing, &real))
            {
                artifacts.push(real);
            }
        }
        Self {
            data,
            private_dirs: slash_roots(BLOCKED_HOME_DIRS),
            private_files: slash_roots(BLOCKED_HOME_FILES),
            artifacts,
            logical_artifacts,
        }
    }

    pub(crate) fn is_artifact(&self, path: &Path) -> bool {
        self.artifacts
            .iter()
            .any(|root| path_starts_with_safe(path, root))
    }

    pub(crate) fn is_logical_artifact(&self, path: &Path) -> bool {
        self.is_artifact(path)
            || self
                .logical_artifacts
                .iter()
                .any(|root| path_starts_with_safe(path, root))
    }

    /// 软链解析前的逻辑路径前置敏感检查：放行白名单技能/计划逻辑目录（交由 `canonicalize` 后再由 `is_sensitive` 严格核验真实落点），
    /// 同时继续前置拦截 `.env`、私钥等敏感文件名与 `.ssh` 等非白名单私密目录。
    pub fn is_sensitive_before_canonicalize(&self, requested_path: &Path) -> bool {
        self.check_sensitive(requested_path, true)
    }

    pub fn is_sensitive(&self, canon_path: &Path) -> bool {
        self.check_sensitive(canon_path, false)
    }

    fn check_sensitive(&self, target_path: &Path, allow_logical_artifact: bool) -> bool {
        if target_path.to_str().is_none() {
            return true;
        }
        let mut inside_safe_session_workspace = false;
        if let Some(canon_data) = self.data.as_deref() {
            for sub in [
                "secrets",
                "bg-tokens",
                "runtime",
                "browser-profile",
                "attachments",
            ] {
                if path_starts_with_safe(target_path, &canon_data.join(sub)) {
                    return true;
                }
            }
            if is_sensitive_session_internal(target_path, canon_data) {
                return true;
            }
            if path_starts_with_safe(target_path, &canon_data.join("sessions")) {
                inside_safe_session_workspace = true;
            }
            if path_starts_with_safe(target_path, canon_data)
                && let Some(name) = target_path.file_name().and_then(|n| n.to_str())
            {
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".db")
                    || lower.ends_with(".db-wal")
                    || lower.ends_with(".db-shm")
                    || lower.ends_with(".db-journal")
                    || lower.ends_with(".key")
                    || lower == "server.json"
                    || lower == "pairing.code"
                    || lower == "server.log"
                    || lower.starts_with("server.log.")
                {
                    return true;
                }
            }
        }

        let allowed_artifact = if allow_logical_artifact {
            self.is_logical_artifact(target_path)
        } else {
            self.is_artifact(target_path)
        };

        // 报告、技能与当前 Hub 的会话工作区白名单只豁免父目录；敏感文件名、私钥后缀仍须校验。
        if (!allowed_artifact
            && !inside_safe_session_workspace
            && self
                .private_dirs
                .iter()
                .any(|root| path_starts_with_safe(target_path, root)))
            || self
                .private_files
                .iter()
                .any(|root| path_starts_with_safe(target_path, root))
        {
            return true;
        }

        for sys_secret in [
            "/proc",
            "/sys",
            "/etc/passwd",
            "/etc/shadow",
            "/etc/sudoers",
            "/private/etc/passwd",
            "/private/etc/shadow",
            "/private/etc/sudoers",
        ] {
            if path_starts_with_safe(target_path, Path::new(sys_secret)) {
                return true;
            }
        }

        let Some(file_name) = target_path.file_name().and_then(|n| n.to_str()) else {
            return true;
        };
        let lower = file_name.to_ascii_lowercase();
        let is_env_template = matches!(
            lower.as_str(),
            ".env.example" | ".env.sample" | ".env.template"
        );
        (!is_env_template && (lower == ".env" || lower.starts_with(".env.")))
            || (lower.starts_with("meshagent-claude-mcp-") && lower.ends_with(".json"))
            || matches!(
                lower.as_str(),
                "id_rsa"
                    | "id_dsa"
                    | "id_ecdsa"
                    | "id_ed25519"
                    | "credentials"
                    | "credentials.json"
                    | "auth.json"
                    | "hubs-v4.json"
                    | "shadow"
                    | "sudoers"
            )
            || lower.ends_with(".pem")
            || lower.ends_with(".key")
            || lower.ends_with(".p12")
            || lower.ends_with(".pfx")
            || lower.ends_with(".kdbx")
    }
}

#[cfg(test)]
pub(crate) fn is_sensitive_path(path: &Path, data_dir: &Path) -> bool {
    PathPolicy::new(data_dir).is_sensitive(path)
}

#[cfg(test)]
#[path = "external_files_tests.rs"]
mod tests;
