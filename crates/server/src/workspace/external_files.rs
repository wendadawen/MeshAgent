//! 项目外文件只读预览安全策略：硬拦截敏感凭据，放行 Agent 产物目录与本会话 Agent 提及路径。

use std::path::{Path, PathBuf};

use crate::workspace::traits::WorkspaceError;

/// 判断请求路径是否为宿主机绝对路径或 `~/` 主目录路径。
pub fn is_absolute_path_str(raw: &str) -> bool {
    let s = raw.trim();
    if s.starts_with('/') || s.starts_with("~/") || s.starts_with("~\\") {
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
    let trimmed = raw.trim();
    if trimmed == "~" {
        return home_dir();
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        let home = home_dir()?;
        return Ok(home.join(rest));
    }
    Ok(PathBuf::from(trimmed))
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

fn to_slash_string(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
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
    "Documents",
    "Desktop",
    "Downloads",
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

/// 判断目标目录是否位于 Hub 数据目录或宿主机敏感凭据目录内部（用于拦截 `ListDirs` 探测，允许浏览 `~` 本身以挑选项目目录）。
pub fn is_inside_sensitive_dir(canon_dir: &Path, data_dir: &Path) -> bool {
    let canon_data = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    if !data_dir.as_os_str().is_empty() && path_starts_with_safe(canon_dir, &canon_data) {
        return true;
    }
    if let Ok(home) = home_dir() {
        let canon_home = std::fs::canonicalize(&home).unwrap_or(home);
        for blocked in BLOCKED_HOME_DIRS {
            let target = canon_home.join(blocked);
            if path_starts_with_safe(canon_dir, &target) {
                return true;
            }
        }
    }
    // 双向拦截系统配置目录（覆盖 macOS `/private` 挂载点与 Linux `/etc` / `/root`，不误伤 `/private/var/folders` 临时目录）。
    for sys_dir in [
        "/etc",
        "/private/etc",
        "/root",
        "/var/root",
        "/private/var/root",
    ] {
        let target = Path::new(sys_dir);
        if path_starts_with_safe(canon_dir, target) || path_starts_with_safe(target, canon_dir) {
            return true;
        }
    }
    false
}

/// 判断目标目录是否指向 Hub 数据目录或宿主机敏感凭据目录（禁止非管理员绑定为会话 cwd）。
pub fn is_sensitive_dir(canon_dir: &Path, data_dir: &Path) -> bool {
    let canon_data = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    if !data_dir.as_os_str().is_empty()
        && (path_starts_with_safe(canon_dir, &canon_data)
            || path_starts_with_safe(&canon_data, canon_dir))
    {
        return true;
    }
    if let Ok(home) = home_dir() {
        let canon_home = std::fs::canonicalize(&home).unwrap_or(home);
        for blocked in BLOCKED_HOME_DIRS {
            let target = canon_home.join(blocked);
            // 双向拦截：既禁止直接绑定敏感目录或其子目录，也禁止绑定包含敏感目录的父目录（如 ~ 或 ~/.config）。
            if path_starts_with_safe(canon_dir, &target)
                || path_starts_with_safe(&target, canon_dir)
            {
                return true;
            }
        }
    }
    // 双向拦截系统配置目录（覆盖 macOS `/private` 挂载点与 Linux `/etc` / `/root`，不误伤 `/private/var/folders` 临时目录）。
    for sys_dir in [
        "/etc",
        "/private/etc",
        "/root",
        "/var/root",
        "/private/var/root",
    ] {
        let target = Path::new(sys_dir);
        if path_starts_with_safe(canon_dir, target) || path_starts_with_safe(target, canon_dir) {
            return true;
        }
    }
    false
}

/// 会话目录内只展示工作文件，交接记录由会话接口单独提供。
fn is_sensitive_session_internal(path: &Path, data: &Path) -> bool {
    let sessions = data.join("sessions");
    if !path_starts_with_safe(path, &sessions) {
        return false;
    }
    let subdir = path.components().nth(sessions.components().count() + 1);
    !subdir.is_some_and(|part| {
        ["workspace", "worktree"].iter().any(|allowed| {
            if cfg!(any(target_os = "macos", target_os = "windows")) {
                part.as_os_str().eq_ignore_ascii_case(*allowed)
            } else {
                part.as_os_str() == *allowed
            }
        })
    })
}

/// 硬安全黑名单：任何角色、无论相对路径还是绝对路径，绝不允许通过预览/搜索接口读取宿主机凭据/私钥/数据库。
pub fn is_sensitive_path(canon_path: &Path, data_dir: &Path) -> bool {
    if !data_dir.as_os_str().is_empty() {
        let canon_data = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
        for sub in [
            "secrets",
            "bg-tokens",
            "runtime",
            "browser-profile",
            "background-tasks",
        ] {
            if path_starts_with_safe(canon_path, &canon_data.join(sub)) {
                return true;
            }
        }
        if is_sensitive_session_internal(canon_path, &canon_data) {
            return true;
        }
        if path_starts_with_safe(canon_path, &canon_data)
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

    if let Ok(home) = home_dir() {
        let canon_home = std::fs::canonicalize(&home).unwrap_or(home);
        // Agent 报告/计划白名单目录（如 ~/.gemini/antigravity-cli/brain、~/.claude/plans）豁免父目录黑名单，
        // 但仍必须通过下方所有敏感文件名与私钥后缀校验（如 .env / *.key / auth.json）。
        let in_artifact_dir = is_agent_artifact_path(canon_path);
        for blocked in BLOCKED_HOME_DIRS {
            if !in_artifact_dir && path_starts_with_safe(canon_path, &canon_home.join(blocked)) {
                return true;
            }
        }
        for blocked in BLOCKED_HOME_FILES {
            if path_starts_with_safe(canon_path, &canon_home.join(blocked)) {
                return true;
            }
        }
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

/// 已知 Agent 报告与计划产物目录白名单（跨角色直接可预览）。
pub fn is_agent_artifact_path(canon_path: &Path) -> bool {
    let Ok(home) = home_dir().and_then(|path| {
        std::fs::canonicalize(path).map_err(|err| WorkspaceError::Io(err.to_string()))
    }) else {
        return false;
    };
    let roots = [
        home.join(".gemini/antigravity-cli/brain"),
        home.join(".claude/plans"),
        home.join(".cursor/plans"),
        home.join(".codex/plans"),
    ];
    roots.iter().any(|root| {
        std::fs::canonicalize(root).ok().is_some_and(|canon_root| {
            canon_root == *root && path_starts_with_safe(canon_path, &canon_root)
        })
    })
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
    let key: String = to_slash_string(&project)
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

fn is_preview_image_ext(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "ico"
    )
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
        start = idx + needle.len().min(1);
        while !text.is_char_boundary(start) && start < text.len() {
            start += 1;
        }
    }
    false
}

fn candidate_path_needles(canon_path: &Path, raw_path: &str) -> Vec<String> {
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
    if let Ok(home) = home_dir() {
        let canon_home = std::fs::canonicalize(&home).unwrap_or(home);
        if let Ok(rel) = canon_path.strip_prefix(&canon_home) {
            push_unique(&mut out, format!("~/{}", to_slash_string(rel)));
        }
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

/// 校验外部绝对路径是否真实出现在本会话 Agent 输出或工具记录中；
/// 若目标为图片且**精确同目录**下有被本会话提及的 Markdown/HTML 文档，亦放行以便文档内相对插图正常加载。
pub fn is_path_mentioned_in_texts(canon_path: &Path, raw_path: &str, texts: &[String]) -> bool {
    let needles = candidate_path_needles(canon_path, raw_path);
    if texts
        .iter()
        .any(|text| needles.iter().any(|n| contains_path_with_boundary(text, n)))
    {
        return true;
    }
    if is_preview_image_ext(canon_path)
        && let Some(parent) = canon_path.parent()
    {
        let dir_prefixes = candidate_path_needles(parent, "")
            .into_iter()
            .map(|p| format!("{}/", p.trim_end_matches('/')))
            .collect::<Vec<_>>();
        for text in texts {
            for prefix in &dir_prefixes {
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
    }
    false
}

#[cfg(test)]
#[path = "external_files_tests.rs"]
mod tests;
