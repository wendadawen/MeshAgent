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

/// 校验原始仓库相对路径（用于 `-z` 输出及无 `a/`/`b/` 前缀的头路径，不做反转义与前缀剥离）。
/// 先查拼接路径再查规范化目标，二者任一命中即拦截，彻底堵死 `.env -> .env.example` 与 `a/link -> ../.env` 软链绕过。
pub(super) fn is_raw_repo_path_sensitive(repo_root: &Path, data_dir: &Path, raw_rel: &str) -> bool {
    if raw_rel.is_empty() || raw_rel == "/dev/null" {
        return false;
    }
    let joined = repo_root.join(raw_rel);
    external_files::is_sensitive_path(&joined, data_dir)
        || std::fs::canonicalize(&joined)
            .is_ok_and(|canon| external_files::is_sensitive_path(&canon, data_dir))
}

/// 校验 diff 头路径（仅用于 `diff --git`、`---`、`+++` 与二进制段等带引号及 `a/`/`b/` 前缀的路径）。
pub(super) fn is_diff_path_sensitive(
    repo_root: &Path,
    data_dir: &Path,
    raw_header_path: &str,
) -> bool {
    let unquoted = unquote_git_path(raw_header_path);
    let trimmed = unquoted.trim();
    if trimmed.is_empty() || trimmed == "/dev/null" {
        return false;
    }
    let rel = trimmed
        .strip_prefix("a/")
        .or_else(|| trimmed.strip_prefix("b/"))
        .unwrap_or(trimmed);
    is_raw_repo_path_sensitive(repo_root, data_dir, rel)
}

/// `git status --porcelain -z` 的单条已过滤记录。
pub(super) struct PorcelainEntry<'a> {
    pub(super) x: char,
    pub(super) y: char,
    /// 去除尾部 `/` 后的原始仓库相对路径。
    pub(super) path: &'a str,
    /// 原始路径是否以 `/` 结尾（`--untracked-files=normal` 下的未跟踪目录）。
    pub(super) is_trailing_dir: bool,
}

/// 解析 `git status --porcelain -z` 输出：统一处理 `R`/`C` 双路径并按原始路径规则过滤敏感凭据。
pub(super) fn parse_porcelain_z<'a>(
    status_out: &'a str,
    repo_root: &'a Path,
    data_dir: &'a Path,
) -> impl Iterator<Item = PorcelainEntry<'a>> {
    let mut records = status_out.split('\0');
    std::iter::from_fn(move || {
        while let Some(rec) = records.next() {
            let bytes = rec.as_bytes();
            if bytes.len() < 4 || !bytes[0].is_ascii() || !bytes[1].is_ascii() || bytes[2] != b' ' {
                continue;
            }
            let x = bytes[0] as char;
            let y = bytes[1] as char;
            let raw_path = &rec[3..];
            let orig_path = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
                records.next()
            } else {
                None
            };
            let is_trailing_dir = raw_path.ends_with('/');
            let path = raw_path.trim_end_matches('/');
            if path.is_empty()
                || is_raw_repo_path_sensitive(repo_root, data_dir, path)
                || orig_path.is_some_and(|orig| {
                    is_raw_repo_path_sensitive(repo_root, data_dir, orig.trim_end_matches('/'))
                })
            {
                continue;
            }
            return Some(PorcelainEntry {
                x,
                y,
                path,
                is_trailing_dir,
            });
        }
        None
    })
}

fn is_unprefixed_header_sensitive(repo_root: &Path, data_dir: &Path, raw: &str) -> bool {
    is_raw_repo_path_sensitive(repo_root, data_dir, raw)
        || (raw.starts_with('"')
            && raw.ends_with('"')
            && is_raw_repo_path_sensitive(repo_root, data_dir, &unquote_git_path(raw)))
}

fn section_touches_sensitive(repo_root: &Path, data_dir: &Path, section: &str) -> bool {
    for line in section.lines() {
        if let Some(rest) = line
            .strip_prefix("diff --cc ")
            .or_else(|| line.strip_prefix("diff --combined "))
            .or_else(|| line.strip_prefix("rename from "))
            .or_else(|| line.strip_prefix("rename to "))
            .or_else(|| line.strip_prefix("copy from "))
            .or_else(|| line.strip_prefix("copy to "))
        {
            if is_unprefixed_header_sensitive(repo_root, data_dir, rest) {
                return true;
            }
        } else if let Some(rest) = line.strip_prefix("diff --git ") {
            let trimmed = rest.trim();
            let Some((left, right)) = trimmed.split_once(" b/") else {
                // 无法解析的 diff 头按 fail-closed 拦截，防绕过。
                return true;
            };
            // `split_once(" b/")` 已消耗右侧的 `b/` 前缀，右侧须按原始仓库路径校验，避免二次剥离 `a/`/`b/`。
            if is_diff_path_sensitive(repo_root, data_dir, left)
                || is_raw_repo_path_sensitive(repo_root, data_dir, right)
            {
                return true;
            }
            if let Some((rleft, rright)) = trimmed.rsplit_once(" b/")
                && (rleft != left || rright != right)
                && (is_diff_path_sensitive(repo_root, data_dir, rleft)
                    || is_raw_repo_path_sensitive(repo_root, data_dir, rright))
            {
                return true;
            }
        } else if let Some(rest) = line
            .strip_prefix("--- ")
            .or_else(|| line.strip_prefix("+++ "))
        {
            let clean = rest.split('\t').next().unwrap_or(rest);
            if is_diff_path_sensitive(repo_root, data_dir, clean) {
                return true;
            }
        } else if let Some(rest) = line.strip_prefix("Binary files ")
            && let Some((left, right_all)) = rest.split_once(" and ")
        {
            let right = right_all.strip_suffix(" differ").unwrap_or(right_all);
            if is_diff_path_sensitive(repo_root, data_dir, left)
                || is_diff_path_sensitive(repo_root, data_dir, right)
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

    #[cfg(unix)]
    #[test]
    fn blocks_env_to_template_and_a_prefix_symlink_bypasses() {
        let base = std::env::temp_dir().join(format!("mesh-diff-sym-{}", uuid::Uuid::new_v4()));
        let data = base.join("hub_data");
        // 场景 1：`.env` 为指向 `.env.example` 的软链，不得绕过敏感拦截泄露历史提交中的凭据。
        let repo1 = base.join("repo1");
        std::fs::create_dir_all(&repo1).expect("创建 repo1");
        std::fs::write(repo1.join(".env.example"), "EXAMPLE=1\n").expect("写模板");
        std::os::unix::fs::symlink(repo1.join(".env.example"), repo1.join(".env"))
            .expect("创建 .env 软链");

        assert!(is_raw_repo_path_sensitive(&repo1, &data, ".env"));
        assert!(is_diff_path_sensitive(&repo1, &data, "a/.env"));
        assert!(is_diff_path_sensitive(&repo1, &data, "b/.env"));
        assert!(!is_raw_repo_path_sensitive(&repo1, &data, ".env.example"));
        let diff1 = concat!(
            "diff --git a/.env b/.env\n",
            "--- a/.env\n",
            "+++ b/.env\n",
            "-SECRET=old_committed_secret\n",
            "+.env.example\n",
            "diff --git a/src/ok.rs b/src/ok.rs\n",
            "--- a/src/ok.rs\n",
            "+++ b/src/ok.rs\n",
            "+pub fn safe() {}\n",
        )
        .to_owned();
        let out1 = filter_sensitive_diff(&repo1, &data, diff1);
        assert!(!out1.contains("old_committed_secret"));
        assert!(out1.contains("pub fn safe() {}"));
        let status1: Vec<_> = parse_porcelain_z(" M .env\0 M .env.example\0", &repo1, &data)
            .map(|e| e.path)
            .collect();
        assert_eq!(status1, vec![".env.example"]);

        // 场景 2：仓库内真实目录 `a/` 下 `a/link -> ../.env`，原始路径不得误剥离 `a/` 前缀。
        let repo2 = base.join("repo2");
        std::fs::create_dir_all(repo2.join("a")).expect("创建 repo2/a");
        std::fs::write(repo2.join(".env"), "SECRET=real\n").expect("写 .env");
        std::fs::write(repo2.join("a/ok.txt"), "ok\n").expect("写 ok.txt");
        std::os::unix::fs::symlink("../.env", repo2.join("a/link")).expect("创建 a/link 软链");

        assert!(is_raw_repo_path_sensitive(&repo2, &data, "a/link"));
        assert!(is_diff_path_sensitive(&repo2, &data, "a/a/link"));
        assert!(is_diff_path_sensitive(&repo2, &data, "b/a/link"));
        assert!(!is_raw_repo_path_sensitive(&repo2, &data, "a/ok.txt"));
        let diff2 = concat!(
            "diff --cc a/link\n",
            "++SECRET_CC\n",
            "diff --git a/safe.txt b/a/link\n",
            "rename from safe.txt\n",
            "rename to a/link\n",
            "+SECRET_RENAME\n",
            "diff --git a/a/link b/a/link\n",
            "--- a/a/link\n",
            "+++ b/a/link\n",
            "+SECRET_DIRECT\n",
            "diff --git a/a/ok.txt b/a/ok.txt\n",
            "--- a/a/ok.txt\n",
            "+++ b/a/ok.txt\n",
            "+ok_change\n",
        )
        .to_owned();
        let out2 = filter_sensitive_diff(&repo2, &data, diff2);
        assert!(!out2.contains("SECRET_CC"));
        assert!(!out2.contains("SECRET_RENAME"));
        assert!(!out2.contains("SECRET_DIRECT"));
        assert!(out2.contains("ok_change"));
        let status2: Vec<_> = parse_porcelain_z(
            " M a/link\0R  safe.txt\0a/link\0 M a/ok.txt\0",
            &repo2,
            &data,
        )
        .map(|e| e.path)
        .collect();
        assert_eq!(status2, vec!["a/ok.txt"]);

        let _ = std::fs::remove_dir_all(&base);
    }
}
