//! 只读文件预览安全策略：向已配对用户放开宿主机普通文件，硬拦截敏感凭据、私钥与 Hub 内部状态文件。

use std::path::{Path, PathBuf};

use crate::workspace::traits::WorkspaceError;

/// 判断请求路径是否为宿主机绝对路径或 `~/` 主目录路径。
pub fn is_absolute_path_str(s: &str) -> bool {
    if s.starts_with('/') || s.starts_with('\\') || s.starts_with("~/") || s.starts_with("~\\") {
        return true;
    }
    let bytes = s.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

/// 展开 `~` / `~/` 前缀为宿主机用户主目录。
pub fn expand_tilde_path(raw: &str) -> Result<PathBuf, WorkspaceError> {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        let home = home_dir()?;
        return Ok(home.join(rest));
    }
    Ok(PathBuf::from(raw))
}

pub(super) fn home_dir() -> Result<PathBuf, WorkspaceError> {
    crate::util::home_dir().ok_or_else(|| WorkspaceError::InvalidPath("无法确定用户主目录".into()))
}

fn to_slash_string(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    // 统一剥离 Windows 扩展长度前缀 `\\?\` / `//?/`，确保历史或未规范路径仍命中私有目录拦截。
    raw.strip_prefix("//?/").map(str::to_owned).unwrap_or(raw)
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

/// Agent 目录内不含凭据的产物与技能子目录（仍受敏感文件名/私钥后缀拦截保护）。
const SAFE_AGENT_SUBDIRS: &[&str] = &[
    ".gemini/antigravity-cli/brain",
    ".gemini/config/skills",
    ".claude/plans",
    ".claude/skills",
    ".claude/commands",
    ".cursor/plans",
    ".cursor/skills",
    ".codex/plans",
    ".codex/skills",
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
}

impl PathPolicy {
    pub fn new(data_dir: &Path) -> Self {
        let data = (!data_dir.as_os_str().is_empty())
            .then(|| std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_owned()));
        let home = home_dir()
            .ok()
            .map(|home| std::fs::canonicalize(&home).unwrap_or(home));
        let roots = |names: &[&str]| -> Vec<PathBuf> {
            home.iter()
                .flat_map(|home| names.iter().map(move |name| home.join(name)))
                .collect()
        };
        let mut artifacts = roots(SAFE_AGENT_SUBDIRS);
        artifacts.retain(|root| std::fs::canonicalize(root).is_ok_and(|real| real == *root));
        Self {
            data,
            private_dirs: roots(BLOCKED_HOME_DIRS),
            private_files: roots(BLOCKED_HOME_FILES),
            artifacts,
        }
    }

    pub(crate) fn is_artifact(&self, path: &Path) -> bool {
        self.artifacts
            .iter()
            .any(|root| path_starts_with_safe(path, root))
    }

    pub fn is_sensitive(&self, canon_path: &Path) -> bool {
        if canon_path.to_str().is_none() {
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
                if path_starts_with_safe(canon_path, &canon_data.join(sub)) {
                    return true;
                }
            }
            if is_sensitive_session_internal(canon_path, canon_data) {
                return true;
            }
            if path_starts_with_safe(canon_path, &canon_data.join("sessions")) {
                inside_safe_session_workspace = true;
            }
            if path_starts_with_safe(canon_path, canon_data)
                && let Some(name) = canon_path.file_name().and_then(|n| n.to_str())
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

        // 报告、技能与当前 Hub 的会话工作区白名单只豁免父目录；敏感文件名、私钥后缀仍须校验。
        if (!self.is_artifact(canon_path)
            && !inside_safe_session_workspace
            && self
                .private_dirs
                .iter()
                .any(|root| path_starts_with_safe(canon_path, root)))
            || self
                .private_files
                .iter()
                .any(|root| path_starts_with_safe(canon_path, root))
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
            if path_starts_with_safe(canon_path, Path::new(sys_secret)) {
                return true;
            }
        }

        let Some(file_name) = canon_path.file_name().and_then(|n| n.to_str()) else {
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
