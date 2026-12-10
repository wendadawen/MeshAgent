//! Git diff / status 敏感路径过滤器：拦截 `diff --git`、`diff --cc`、`diff --combined`、重命名与二进制段中的凭据文件。

use std::path::Path;

use crate::workspace::external_files;

pub(super) fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return trimmed.to_owned();
    };
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'n' => out.push(b'\n'),
                b't' => out.push(b'\t'),
                b'r' => out.push(b'\r'),
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                b'0'..=b'7'
                    if i + 3 < bytes.len()
                        && bytes[i + 1..i + 4].iter().all(|b| matches!(b, b'0'..=b'7')) =>
                {
                    if let Ok(val) = u8::from_str_radix(&inner[i + 1..i + 4], 8) {
                        out.push(val);
                        i += 4;
                        continue;
                    }
                    out.push(bytes[i + 1]);
                }
                other => out.push(other),
            }
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(super) fn is_repo_path_sensitive(repo_root: &Path, data_dir: &Path, raw: &str) -> bool {
    let unquoted = unquote_git_path(raw);
    let trimmed = unquoted.trim();
    if trimmed.is_empty() || trimmed == "/dev/null" {
        return false;
    }
    let rel = trimmed
        .strip_prefix("a/")
        .or_else(|| trimmed.strip_prefix("b/"))
        .unwrap_or(trimmed);
    let joined = repo_root.join(rel);
    let check_path = std::fs::canonicalize(&joined).unwrap_or(joined);
    external_files::is_sensitive_path(&check_path, data_dir)
}

fn section_touches_sensitive(repo_root: &Path, data_dir: &Path, section: &str) -> bool {
    for line in section.lines() {
        if let Some(rest) = line
            .strip_prefix("diff --cc ")
            .or_else(|| line.strip_prefix("diff --combined "))
        {
            if is_repo_path_sensitive(repo_root, data_dir, rest) {
                return true;
            }
        } else if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some((left, right)) = rest.trim().split_once(" b/") {
                if is_repo_path_sensitive(repo_root, data_dir, left)
                    || is_repo_path_sensitive(repo_root, data_dir, right)
                {
                    return true;
                }
            } else {
                // 无法解析的 diff 头按 fail-closed 拦截，防绕过。
                return true;
            }
        } else if let Some(rest) = line
            .strip_prefix("--- ")
            .or_else(|| line.strip_prefix("+++ "))
            .or_else(|| line.strip_prefix("rename from "))
            .or_else(|| line.strip_prefix("rename to "))
            .or_else(|| line.strip_prefix("copy from "))
            .or_else(|| line.strip_prefix("copy to "))
        {
            let clean = rest.split('\t').next().unwrap_or(rest);
            if is_repo_path_sensitive(repo_root, data_dir, clean) {
                return true;
            }
        } else if let Some(rest) = line.strip_prefix("Binary files ")
            && let Some((left, right_all)) = rest.split_once(" and ")
        {
            let right = right_all.strip_suffix(" differ").unwrap_or(right_all);
            if is_repo_path_sensitive(repo_root, data_dir, left)
                || is_repo_path_sensitive(repo_root, data_dir, right)
            {
                return true;
            }
        }
    }
    false
}

/// 过滤 git diff / show 输出中涉及敏感凭据文件的分段（覆盖 `diff --git`、`diff --cc`、`diff --combined` 及 rename/copy/binary）。
pub(super) fn filter_sensitive_diff(repo_root: &Path, data_dir: &Path, raw: String) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut section = String::new();
    let mut in_section = false;
    for line in raw.split_inclusive('\n') {
        let starts = line.starts_with("diff --git ")
            || line.starts_with("diff --cc ")
            || line.starts_with("diff --combined ");
        if starts {
            if in_section && !section_touches_sensitive(repo_root, data_dir, &section) {
                out.push_str(&section);
            }
            section.clear();
            in_section = true;
        }
        if in_section {
            section.push_str(line);
        }
    }
    if in_section && !section_touches_sensitive(repo_root, data_dir, &section) {
        out.push_str(&section);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_combined_rename_and_quoted_sensitive_sections() {
        let repo = Path::new("/tmp/mesh-repo");
        let data = Path::new("/tmp/mesh-data");
        let raw = concat!(
            "diff --cc .env\n",
            "index 111,222..333\n",
            "+++ b/.env\n",
            "++SECRET=leaked\n",
            "diff --git a/my b/dir/.env b/safe.txt\n",
            "rename from my b/dir/.env\n",
            "rename to safe.txt\n",
            "--- a/my b/dir/.env\n",
            "+++ b/safe.txt\n",
            "+SECRET=rename_leaked\n",
            "diff --git a/src/lib.rs b/src/lib.rs\n",
            "--- a/src/lib.rs\n",
            "+++ b/src/lib.rs\n",
            "+pub fn ok() {}\n",
        )
        .to_owned();
        let filtered = filter_sensitive_diff(repo, data, raw);
        assert!(!filtered.contains("leaked"));
        assert!(!filtered.contains("rename_leaked"));
        assert!(filtered.contains("pub fn ok() {}"));
    }
}
