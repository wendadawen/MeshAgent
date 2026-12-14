//! 项目外文件只读预览安全策略：硬拦截敏感凭据，放行 Agent 产物目录与本会话 Agent 提及路径。

use std::path::{Path, PathBuf};

use crate::workspace::file_content::is_preview_image_path;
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
    "Library/Keychains",
    "Library/Messages",
    "Library/Mail",
    "Library/Cookies",
    "Library/Application Support",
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
pub(crate) struct PathPolicy {
    data: Option<PathBuf>,
    private_dirs: Vec<PathBuf>,
    private_files: Vec<PathBuf>,
    artifacts: Vec<PathBuf>,
}

impl PathPolicy {
    pub(crate) fn new(data_dir: &Path) -> Self {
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
        let mut artifacts = roots(&[
            ".gemini/antigravity-cli/brain",
            ".claude/plans",
            ".cursor/plans",
            ".codex/plans",
        ]);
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

    pub(crate) fn is_sensitive(&self, canon_path: &Path) -> bool {
        if canon_path.to_str().is_none() {
            return true;
        }
        if let Some(canon_data) = self.data.as_deref() {
            for sub in ["secrets", "bg-tokens", "runtime", "browser-profile"] {
                if path_starts_with_safe(canon_path, &canon_data.join(sub)) {
                    return true;
                }
            }
            if is_sensitive_session_internal(canon_path, canon_data) {
                return true;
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

        // 报告白名单只豁免父目录；敏感文件名、私钥后缀仍须校验。
        if (!self.is_artifact(canon_path)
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
            || matches!(
                lower.as_str(),
                "id_rsa"
                    | "id_dsa"
                    | "id_ecdsa"
                    | "id_ed25519"
                    | "credentials"
                    | "credentials.json"
                    | "auth.json"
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

pub fn is_sensitive_path(path: &Path, data_dir: &Path) -> bool {
    PathPolicy::new(data_dir).is_sensitive(path)
}

/// Cursor 画布仅由所属项目的会话显式引用后读取。只识别固定目录中的单个画布源文件及其数据文件。
/// 返回规范化后的候选文件路径和对应的源文件；不把整个编辑器目录加入通用产物白名单。
pub fn cursor_canvas_artifact(requested: &Path, project_root: &Path) -> Option<(PathBuf, PathBuf)> {
    cursor_canvas_artifact_in(requested, project_root, &home_dir().ok()?)
}

fn cursor_canvas_artifact_in(
    requested: &Path,
    project_root: &Path,
    home: &Path,
) -> Option<(PathBuf, PathBuf)> {
    let name = requested.file_name()?.to_str()?;
    if name.starts_with('.') {
        return None;
    }
    let source_name = if name.ends_with(".canvas.tsx") {
        name.to_owned()
    } else {
        format!("{}.canvas.tsx", name.strip_suffix(".canvas.data.json")?)
    };
    let home = std::fs::canonicalize(home).ok()?;
    let project = std::fs::canonicalize(project_root).ok()?;
    // Cursor 使用工作区路径的目录键（分隔符与版本号中的点转换为连字符）。
    let key: String = project
        .to_str()?
        .replace('\\', "/")
        .trim_start_matches('/')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let directory = home.join(".cursor/projects").join(key).join("canvases");
    let canonical_directory = std::fs::canonicalize(&directory).ok()?;
    if canonical_directory != directory
        || std::fs::canonicalize(requested.parent()?).ok()? != canonical_directory
    {
        return None;
    }
    let source = directory.join(source_name);
    if std::fs::canonicalize(&source).ok()? != source || !source.is_file() {
        return None;
    }
    let target = directory.join(name);
    // 允许合法画布的数据文件尚未创建；若存在则必须是原目录中的普通文件。
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_file() && std::fs::canonicalize(&target).ok()? == target => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        _ => return None,
    }
    Some((target, source))
}

fn is_path_body_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '\\' | '%' | '~')
}

/// 要求目标路径在正文里前后处于完整边界，避免 `/tmp/a` 误命中 `/tmp/app/x` 或 `/etc/passwd` 误命中 `/etc/passwd.sample`。
fn contains_path_with_boundary(text: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(rel) = text[start..].find(needle) {
        let idx = start + rel;
        let end = idx + needle.len();
        let prev_ok = text[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !is_path_body_char(c));
        let next_ok = text[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_path_body_char(c));
        if prev_ok && next_ok {
            return true;
        }
        start = idx + 1;
        while !text.is_char_boundary(start) && start < text.len() {
            start += 1;
        }
    }
    false
}

fn candidate_path_needles(canon_path: &Path, raw_path: &str, home: Option<&Path>) -> Vec<String> {
    let mut out = Vec::new();
    let push_unique = |out: &mut Vec<String>, s: String| {
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    };
    let canon_str = to_slash_string(canon_path);
    push_unique(&mut out, canon_str.clone());
    if let Some(stripped) = canon_str.strip_prefix("/private/") {
        push_unique(&mut out, format!("/{stripped}"));
    }
    let raw_norm = raw_path.trim().replace('\\', "/");
    if !raw_norm.is_empty() && !raw_norm.contains("..") {
        push_unique(&mut out, raw_norm);
    }
    if let Some(home) = home
        && let Ok(rel) = canon_path.strip_prefix(home)
    {
        push_unique(&mut out, format!("~/{}", to_slash_string(rel)));
    }
    let paths = out.clone();
    for path in paths {
        let encoded: String = path
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.' | b'~' | b':')
                {
                    char::from(b).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        push_unique(&mut out, encoded.clone());
        if is_absolute_path_str(&path) && !path.starts_with('~') {
            let slash = if path.starts_with('/') { "" } else { "/" };
            for authority in ["file://", "file://localhost"] {
                push_unique(&mut out, format!("{authority}{slash}{path}"));
                push_unique(&mut out, format!("{authority}{slash}{encoded}"));
            }
        }
    }
    out
}

/// 分页扫描会话时复用路径候选，避免每页重新访问主目录。
pub(crate) struct MentionPaths {
    needles: Vec<String>,
    dir_prefixes: Vec<String>,
}

impl MentionPaths {
    pub(crate) fn new(path: &Path, raw: &str) -> Self {
        let home = home_dir()
            .ok()
            .map(|dir| std::fs::canonicalize(&dir).unwrap_or(dir));
        let needles = candidate_path_needles(path, raw, home.as_deref());
        let dir_prefixes = if is_preview_image_path(path)
            && let Some(parent) = path.parent()
        {
            candidate_path_needles(parent, "", home.as_deref())
                .into_iter()
                .map(|p| format!("{}/", p.trim_end_matches('/')))
                .collect()
        } else {
            Vec::new()
        };
        Self {
            needles,
            dir_prefixes,
        }
    }

    /// 图片允许引用精确同目录下的 Markdown 或 HTML 文档。
    pub(crate) fn matches(&self, texts: &[String]) -> bool {
        if texts.iter().any(|text| {
            self.needles
                .iter()
                .any(|n| contains_path_with_boundary(text, n))
        }) {
            return true;
        }
        for text in texts {
            for prefix in &self.dir_prefixes {
                let mut offset = 0;
                while let Some(rel) = text[offset..].find(prefix.as_str()) {
                    let idx = offset + rel;
                    let rest = &text[idx + prefix.len()..];
                    let boundary = text[..idx]
                        .chars()
                        .next_back()
                        .is_none_or(|c| !is_path_body_char(c));
                    let token: String = rest
                        .chars()
                        .take_while(|c| {
                            !c.is_whitespace() && !matches!(c, ')' | ']' | '"' | '\'' | '>' | '#')
                        })
                        .collect();
                    // 严禁跨子目录匹配（防止提及 /a/b/doc.md 时放行祖先目录 /a/secret.png）
                    let lower = token.to_ascii_lowercase();
                    if boundary
                        && !token.contains('/')
                        && !token.contains('\\')
                        && !lower.contains("%2f")
                        && !lower.contains("%5c")
                        && (lower.ends_with(".md")
                            || lower.ends_with(".markdown")
                            || lower.ends_with(".mdx")
                            || lower.ends_with(".html")
                            || lower.ends_with(".htm"))
                    {
                        return true;
                    }
                    offset = idx + prefix.len();
                }
            }
        }
        false
    }
}

pub fn is_path_mentioned_in_texts(canon_path: &Path, raw_path: &str, texts: &[String]) -> bool {
    MentionPaths::new(canon_path, raw_path).matches(texts)
}

#[cfg(test)]
#[path = "external_files_tests.rs"]
mod tests;
