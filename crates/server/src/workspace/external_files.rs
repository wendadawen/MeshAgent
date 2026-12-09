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

/// 展开 `~/` 前缀为宿主机用户主目录。
pub fn expand_tilde_path(raw: &str) -> Result<PathBuf, WorkspaceError> {
    let trimmed = raw.trim();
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

/// 硬安全黑名单：任何角色、哪怕会话里提到过，也绝不允许通过预览接口读取宿主机凭据/私钥/数据库。
pub fn is_sensitive_path(canon_path: &Path, data_dir: &Path) -> bool {
    let canon_data = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    for sub in ["secrets", "bg-tokens", "runtime", "browser-profile"] {
        if canon_path.starts_with(canon_data.join(sub)) {
            return true;
        }
    }
    if canon_path.starts_with(&canon_data)
        && let Some(name) = canon_path.file_name().and_then(|n| n.to_str())
    {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".db")
            || lower.ends_with(".db-wal")
            || lower.ends_with(".db-shm")
            || lower.ends_with(".key")
            || lower == "server.json"
        {
            return true;
        }
    }

    if let Ok(home) = home_dir() {
        let canon_home = std::fs::canonicalize(&home).unwrap_or(home);
        for blocked in [
            ".ssh",
            ".gnupg",
            ".aws",
            ".kube",
            ".docker",
            ".config/gh",
            ".config/gcloud",
            "Library/Keychains",
            ".netrc",
            ".git-credentials",
            ".npmrc",
            ".pypirc",
            ".bash_history",
            ".zsh_history",
        ] {
            if canon_path.starts_with(canon_home.join(blocked)) {
                return true;
            }
        }
    }

    let Some(file_name) = canon_path.file_name().and_then(|n| n.to_str()) else {
        return true;
    };
    let lower = file_name.to_ascii_lowercase();
    if lower == ".env"
        || lower.starts_with(".env.")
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
    {
        return true;
    }
    false
}

/// 已知 Agent 报告与计划产物目录白名单（跨角色直接可预览）。
pub fn is_agent_artifact_path(canon_path: &Path) -> bool {
    let Ok(home) = home_dir() else {
        return false;
    };
    let roots = [
        home.join(".gemini/antigravity-cli/brain"),
        home.join(".claude/plans"),
        home.join(".cursor/plans"),
        home.join(".codex/plans"),
    ];
    roots.iter().any(|root| {
        std::fs::canonicalize(root)
            .ok()
            .is_some_and(|canon_root| canon_path.starts_with(canon_root))
    })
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

fn candidate_path_needles(canon_path: &Path, raw_path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |s: String| {
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    };
    let canon_str = to_slash_string(canon_path);
    push_unique(canon_str.clone());
    if let Some(stripped) = canon_str.strip_prefix("/private/") {
        push_unique(format!("/{stripped}"));
    }
    let raw_norm = raw_path.trim().replace('\\', "/");
    if !raw_norm.is_empty() {
        push_unique(raw_norm);
    }
    if let Ok(home) = home_dir() {
        let canon_home = std::fs::canonicalize(&home).unwrap_or(home);
        if let Ok(rel) = canon_path.strip_prefix(&canon_home) {
            push_unique(format!("~/{}", to_slash_string(rel)));
        }
    }
    out
}

/// 校验外部绝对路径是否真实出现在本会话 Agent 输出或工具记录中；
/// 若目标为图片且同目录下有被本会话提及的 Markdown/HTML 文档，亦放行以便文档内相对插图正常加载。
pub fn is_path_mentioned_in_texts(canon_path: &Path, raw_path: &str, texts: &[String]) -> bool {
    let needles = candidate_path_needles(canon_path, raw_path);
    if texts
        .iter()
        .any(|text| needles.iter().any(|n| text.contains(n.as_str())))
    {
        return true;
    }
    if is_preview_image_ext(canon_path)
        && let Some(parent) = canon_path.parent()
    {
        let mut dir_prefixes = vec![format!("{}/", to_slash_string(parent))];
        if let Some(stripped) = dir_prefixes[0].strip_prefix("/private/") {
            dir_prefixes.push(format!("/{stripped}"));
        }
        for text in texts {
            for prefix in &dir_prefixes {
                if let Some(idx) = text.find(prefix.as_str()) {
                    let rest = &text[idx + prefix.len()..];
                    let token: String = rest
                        .chars()
                        .take_while(|c| {
                            !c.is_whitespace() && !matches!(c, ')' | ']' | '"' | '\'' | '>')
                        })
                        .collect();
                    let lower = token.to_ascii_lowercase();
                    if lower.ends_with(".md")
                        || lower.ends_with(".markdown")
                        || lower.ends_with(".mdx")
                        || lower.ends_with(".html")
                        || lower.ends_with(".htm")
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_path_blocks_credentials_and_hub_internals() {
        let data_dir = PathBuf::from("/tmp/mesh-data");
        assert!(is_sensitive_path(
            Path::new("/tmp/mesh-data/secrets/hub.key"),
            &data_dir
        ));
        assert!(is_sensitive_path(
            Path::new("/tmp/mesh-data/mesh.db"),
            &data_dir
        ));
        assert!(is_sensitive_path(
            Path::new("/Users/me/project/.env"),
            &data_dir
        ));
        assert!(is_sensitive_path(
            Path::new("/Users/me/project/.env.production"),
            &data_dir
        ));
        assert!(is_sensitive_path(
            Path::new("/Users/me/.codex/auth.json"),
            &data_dir
        ));
        assert!(!is_sensitive_path(
            Path::new("/Users/me/code/demo-app/report.md"),
            &data_dir
        ));
    }

    #[test]
    fn session_mention_matches_exact_path_and_sibling_md_image_only() {
        let texts = vec![
            "分析完成，详见 [报告](file:///Users/me/notes/triage.md) 与 /Users/me/code/demo-app/core.py".to_owned(),
        ];
        assert!(is_path_mentioned_in_texts(
            Path::new("/Users/me/code/demo-app/core.py"),
            "/Users/me/code/demo-app/core.py",
            &texts
        ));
        assert!(!is_path_mentioned_in_texts(
            Path::new("/Users/me/code/demo-app/other.py"),
            "/Users/me/code/demo-app/other.py",
            &texts
        ));
        assert!(is_path_mentioned_in_texts(
            Path::new("/Users/me/notes/chart.png"),
            "/Users/me/notes/chart.png",
            &texts
        ));
        assert!(!is_path_mentioned_in_texts(
            Path::new("/Users/me/notes/secret.txt"),
            "/Users/me/notes/secret.txt",
            &texts
        ));
    }
}
