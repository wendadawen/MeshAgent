//! Git diff / status 路径策略：文件头按 Git C 风格解码；`-z` 原始路径不反转义、不剥前缀。

use crate::workspace::external_files::PathPolicy;
use crate::workspace::traits::WorkspaceError;
use mesh_protocol::GitStatusFile;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub(super) struct RepoPaths {
    root: PathBuf,
    policy: PathPolicy,
}

impl RepoPaths {
    pub(super) fn new(root: &Path, data: &Path) -> Self {
        Self {
            root: root.to_owned(),
            policy: PathPolicy::new(data),
        }
    }

    // 先查逻辑名再查真实目标，二者任一命中即拦截。
    pub(super) fn sensitive(&self, rel: &str) -> bool {
        if rel.is_empty() || rel == "/dev/null" {
            return false;
        }
        let joined = self.root.join(rel);
        self.policy.is_sensitive(&joined)
            || std::fs::canonicalize(&joined).is_ok_and(|path| self.policy.is_sensitive(&path))
    }

    /// 未跟踪文件只能取仓库内普通文件，且逻辑路径和规范路径都必须允许访问。
    pub(super) fn worktree_file(&self, rel: &str) -> Option<std::fs::File> {
        let path = self.root.join(rel);
        if self.policy.is_sensitive(&path) || !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let target = path.canonicalize().ok()?;
        if !target.starts_with(self.root.canonicalize().ok()?) || self.policy.is_sensitive(&target)
        {
            return None;
        }
        let file = std::fs::File::open(target).ok()?;
        file.metadata().ok()?.is_file().then_some(file)
    }

    fn header_sensitive(&self, raw: &str, prefixed: bool) -> bool {
        // 正文可容忍替代字符，但不能据此重新寻址可能已经损坏的文件名。
        if raw.contains(char::REPLACEMENT_CHARACTER) {
            return true;
        }
        let Some(path) = unquote_git_path(raw) else {
            return true;
        };
        let rel = if prefixed {
            path.strip_prefix("a/")
                .or_else(|| path.strip_prefix("b/"))
                .unwrap_or(&path)
        } else {
            &path
        };
        rel.is_empty() || self.sensitive(rel)
    }
}

/// 将策略根探测和整批路径的真实目标检查一起移出异步工作线程。
pub(super) async fn with_repo_paths<T: Send + 'static>(
    root: &Path,
    data: &Path,
    work: impl FnOnce(&RepoPaths) -> T + Send + 'static,
) -> Result<T, WorkspaceError> {
    let (root, data) = (root.to_owned(), data.to_owned());
    tokio::task::spawn_blocking(move || work(&RepoPaths::new(&root, &data)))
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))
}

fn unquote_git_path(raw: &str) -> Option<Cow<'_, str>> {
    let Some(quoted) = raw.strip_prefix('"') else {
        return Some(Cow::Borrowed(raw));
    };
    let inner = quoted.strip_suffix('"')?;
    let mut out = Vec::with_capacity(inner.len());
    let mut bytes = inner.bytes();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'"' => return None,
            b'\\' => match bytes.next()? {
                b'a' => 7,
                b'b' => 8,
                b't' => 9,
                b'n' => 10,
                b'v' => 11,
                b'f' => 12,
                b'r' => 13,
                escaped @ (b'"' | b'\\') => escaped,
                first @ b'0'..=b'3' => {
                    let [second @ b'0'..=b'7', third @ b'0'..=b'7'] =
                        [bytes.next()?, bytes.next()?]
                    else {
                        return None;
                    };
                    (first - b'0') * 64 + (second - b'0') * 8 + (third - b'0')
                }
                _ => return None,
            },
            byte => byte,
        });
    }
    String::from_utf8(out).ok().map(Cow::Owned)
}

/// 引号内允许空格、转义引号和字面量 ` b/`，不能直接按空白分词。
fn header_pair_sensitive(paths: &RepoPaths, pair: &str) -> bool {
    let check = |left: &str, right: &str| {
        paths.header_sensitive(left, true) || paths.header_sensitive(right, true)
    };
    if let Some(quoted) = pair.strip_prefix('"') {
        let mut escaped = false;
        for (i, byte) in quoted.bytes().enumerate() {
            if !escaped && byte == b'"' {
                let (left, rest) = pair.split_at(i + 2);
                return rest
                    .strip_prefix(' ')
                    .is_none_or(|right| check(left, right));
            }
            escaped = !escaped && byte == b'\\';
        }
        return true;
    }
    if let Some(pos) = pair.find(" \"") {
        return check(&pair[..pos], &pair[pos + 1..]);
    }
    // 未加引号的路径也可能包含空格；首尾两种切分都要检查。
    let Some(first) = pair.find(" b/") else {
        return true;
    };
    let last = pair.rfind(" b/").unwrap_or(first);
    check(&pair[..first], &pair[first + 1..])
        || (first != last && check(&pair[..last], &pair[last + 1..]))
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
    paths: &'a RepoPaths,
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
                || paths.sensitive(path)
                || orig_path.is_some_and(|orig| paths.sensitive(orig.trim_end_matches('/')))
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

fn section_touches_sensitive(paths: &RepoPaths, section: &str) -> bool {
    for line in section.lines() {
        if line.starts_with("@@") || line == "GIT binary patch" {
            break;
        }
        if let Some(rest) = line
            .strip_prefix("diff --cc ")
            .or_else(|| line.strip_prefix("diff --combined "))
            .or_else(|| line.strip_prefix("rename from "))
            .or_else(|| line.strip_prefix("rename to "))
            .or_else(|| line.strip_prefix("copy from "))
            .or_else(|| line.strip_prefix("copy to "))
        {
            if paths.header_sensitive(rest, false) {
                return true;
            }
        } else if let Some(rest) = line.strip_prefix("diff --git ") {
            if header_pair_sensitive(paths, rest) {
                return true;
            }
        } else if let Some(rest) = line
            .strip_prefix("--- ")
            .or_else(|| line.strip_prefix("+++ "))
        {
            let clean = rest.split('\t').next().unwrap_or(rest);
            if paths.header_sensitive(clean, true) {
                return true;
            }
        } else if let Some(rest) = line.strip_prefix("Binary files ")
            && let Some((left, right_all)) = rest.split_once(" and ")
        {
            let right = right_all.strip_suffix(" differ").unwrap_or(right_all);
            if paths.header_sensitive(left, true) || paths.header_sensitive(right, true) {
                return true;
            }
        }
    }
    false
}

/// 过滤 git diff / show 输出中涉及敏感凭据文件的分段（覆盖 `diff --git`、`diff --cc`、`diff --combined` 及 rename/copy/binary）。
pub(super) fn filter_sensitive_diff(paths: &RepoPaths, raw: String) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut section = String::new();
    let mut in_section = false;
    for line in raw.split_inclusive('\n') {
        let starts = line.starts_with("diff --git ")
            || line.starts_with("diff --cc ")
            || line.starts_with("diff --combined ");
        if starts {
            if in_section && !section_touches_sensitive(paths, &section) {
                out.push_str(&section);
            }
            section.clear();
            in_section = true;
        }
        if in_section {
            section.push_str(line);
        }
    }
    if in_section && !section_touches_sensitive(paths, &section) {
        out.push_str(&section);
    }
    out
}

pub(super) struct NameStatusEntry<'a> {
    pub(super) kind: char,
    pub(super) old_path: Option<&'a str>,
    pub(super) path: &'a str,
}

/// 解析 `-M --name-status -z` 输出，保留 `R`/`C` 的 `(old_path, new_path)` 配对。
pub(super) fn parse_name_status_z(status: &str) -> Vec<NameStatusEntry<'_>> {
    let end = status.rfind('\0').map_or(0, |n| n + 1);
    let mut fields = status[..end].split_terminator('\0');
    let mut out = Vec::new();
    while let Some(code) = fields.next() {
        let Some(kind) = code.chars().next() else {
            continue;
        };
        let Some(first) = fields.next() else { break };
        if matches!(kind, 'R' | 'C') {
            let Some(new_path) = fields.next() else { break };
            out.push(NameStatusEntry {
                kind,
                old_path: Some(first),
                path: new_path,
            });
        } else {
            out.push(NameStatusEntry {
                kind,
                old_path: None,
                path: first,
            });
        }
    }
    out
}

/// 单文件 Git Diff / Show 的重命名感知路径解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SingleFilePathspec {
    /// 目标文件在当前比较集中无变更。
    Untouched,
    /// 普通文件变更（传 `-- <path>`）。
    Single(String),
    /// 非敏感重命名/拷贝配对（传 `-M -- <old_path> <new_path>`）。
    Renamed { old_path: String, new_path: String },
}

/// 基于不带单路径裁剪的 `-M --name-status -z` 解析单文件重命名/拷贝配对，拦截任一侧触及敏感凭据的路径。
pub(super) fn resolve_single_file_from_name_status(
    paths: &RepoPaths,
    status_z: &str,
    candidates: &[String],
) -> Result<SingleFilePathspec, WorkspaceError> {
    let denied = || WorkspaceError::FileAccessDenied("禁止查看受保护的敏感凭据文件差异".into());
    let entries = parse_name_status_z(status_z);
    for cand in candidates {
        let mut matched = false;
        let mut rename_pair: Option<(String, String)> = None;
        for entry in &entries {
            let hits =
                entry.path == cand || (entry.kind == 'R' && entry.old_path == Some(cand.as_str()));
            if !hits {
                continue;
            }
            matched = true;
            if paths.sensitive(cand)
                || paths.sensitive(entry.path)
                || entry.old_path.is_some_and(|old| paths.sensitive(old))
            {
                return Err(denied());
            }
            if let Some(old) = entry.old_path
                && old != entry.path
            {
                rename_pair = Some((old.to_owned(), entry.path.to_owned()));
            }
        }
        if matched {
            return Ok(match rename_pair {
                Some((old_path, new_path)) => SingleFilePathspec::Renamed { old_path, new_path },
                None => SingleFilePathspec::Single(cand.clone()),
            });
        }
    }
    if let Some(sub_cand) = candidates.get(1)
        && paths.root.join(sub_cand).symlink_metadata().is_ok()
    {
        if paths.sensitive(sub_cand) {
            return Err(denied());
        }
        return Ok(SingleFilePathspec::Untouched);
    }
    if candidates.iter().any(|c| paths.sensitive(c)) {
        return Err(denied());
    }
    Ok(SingleFilePathspec::Untouched)
}

pub(super) async fn resolve_single_file_pathspec(
    repo_root: &Path,
    data_dir: &Path,
    status_z: String,
    candidates: Vec<String>,
) -> Result<SingleFilePathspec, WorkspaceError> {
    with_repo_paths(repo_root, data_dir, move |paths| {
        resolve_single_file_from_name_status(paths, &status_z, &candidates)
    })
    .await?
}

// -z 的状态、路径各自占一个字段；重命名的 numstat 则以空路径引出旧、新两个字段。
pub(in crate::workspace) fn parse_commit_files(
    paths: &RepoPaths,
    status: &str,
    numstat: &str,
) -> Vec<mesh_protocol::GitFileChange> {
    let complete = |s: &str| s.rfind('\0').map_or(0, |n| n + 1);
    let mut by_path = std::collections::HashMap::new();
    for entry in parse_name_status_z(status) {
        if entry.old_path.is_some_and(|old| paths.sensitive(old)) {
            continue;
        }
        by_path.insert(entry.path, entry.kind);
    }
    let mut fields = numstat[..complete(numstat)].split_terminator('\0');
    let mut files = Vec::new();
    while let Some(record) = fields.next() {
        let mut parts = record.splitn(3, '\t');
        let (Some(add), Some(del), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let path = if path.is_empty() {
            let (Some(old), Some(new)) = (fields.next(), fields.next()) else {
                break;
            };
            if paths.sensitive(old) {
                continue;
            }
            new
        } else {
            path
        };
        let Some(kind) = by_path.get(path) else {
            continue;
        };
        if !path.is_empty() && !paths.sensitive(path) {
            files.push(mesh_protocol::GitFileChange {
                path: path.to_owned(),
                status: kind.to_string(),
                additions: add.parse().unwrap_or(0),
                deletions: del.parse().unwrap_or(0),
            });
        }
    }
    files
}

/// 从脏文件清单聚合祖先目录集合（升序去重）；会话根目录位于仓库子目录时自动映射为相对路径。
pub(super) fn collect_session_dirty_dirs(
    canon_repo: &Path,
    dir: &Path,
    dirty_files: &[GitStatusFile],
) -> Vec<String> {
    let canon_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let prefix = canon_dir
        .strip_prefix(canon_repo)
        .ok()
        .and_then(super::files::to_slash_path)
        .filter(|p| !p.is_empty())
        .map(|p| format!("{p}/"));
    let mut dirs = BTreeSet::new();
    for file in dirty_files {
        let Some(mut cur) = (match prefix.as_deref() {
            Some(p) => file.path.strip_prefix(p),
            None => Some(file.path.as_str()),
        }) else {
            continue;
        };
        while let Some((parent, _)) = cur.rsplit_once('/') {
            if parent.is_empty() || !dirs.insert(parent.to_owned()) {
                break;
            }
            cur = parent;
        }
    }
    dirs.into_iter().collect()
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
        let filtered = filter_sensitive_diff(&RepoPaths::new(repo, data), raw);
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

        let paths1 = RepoPaths::new(&repo1, &data);
        assert!(paths1.sensitive(".env"));
        assert!(paths1.header_sensitive("a/.env", true));
        assert!(paths1.header_sensitive("b/.env", true));
        assert!(!paths1.sensitive(".env.example"));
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
        let out1 = filter_sensitive_diff(&paths1, diff1);
        assert!(!out1.contains("old_committed_secret"));
        assert!(out1.contains("pub fn safe() {}"));
        let status1: Vec<_> = parse_porcelain_z(" M .env\0 M .env.example\0", &paths1)
            .map(|e| e.path)
            .collect();
        assert_eq!(status1, vec![".env.example"]);

        // 场景 2：仓库内真实目录 `a/` 下 `a/link -> ../.env`，原始路径不得误剥离 `a/` 前缀。
        let repo2 = base.join("repo2");
        std::fs::create_dir_all(repo2.join("a")).expect("创建 repo2/a");
        std::fs::write(repo2.join(".env"), "SECRET=real\n").expect("写 .env");
        std::fs::write(repo2.join("a/ok.txt"), "ok\n").expect("写 ok.txt");
        std::os::unix::fs::symlink("../.env", repo2.join("a/link")).expect("创建 a/link 软链");

        let paths2 = RepoPaths::new(&repo2, &data);
        assert!(paths2.sensitive("a/link"));
        assert!(paths2.header_sensitive("a/a/link", true));
        assert!(paths2.header_sensitive("b/a/link", true));
        assert!(!paths2.sensitive("a/ok.txt"));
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
        let out2 = filter_sensitive_diff(&paths2, diff2);
        assert!(!out2.contains("SECRET_CC"));
        assert!(!out2.contains("SECRET_RENAME"));
        assert!(!out2.contains("SECRET_DIRECT"));
        assert!(out2.contains("ok_change"));
        let status2: Vec<_> =
            parse_porcelain_z(" M a/link\0R  safe.txt\0a/link\0 M a/ok.txt\0", &paths2)
                .map(|e| e.path)
                .collect();
        assert_eq!(status2, vec!["a/ok.txt"]);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn quoted_headers_are_decoded_but_hunk_lines_are_not_paths() {
        let paths = RepoPaths::new(Path::new("."), Path::new(""));
        let raw = concat!(
            "diff --git \"a/strange\\t\\\" b/ok\" \"b/strange\\t\\\" b/ok\"\n",
            "@@ -1 +1 @@\n--- a/.env\n+++ b/.env\n",
            "diff --git a/ok \"b/\\056env\"\n+secret\n",
            "diff --git \"a/\\377\" b/other\n+invalid\n",
        );
        let filtered = filter_sensitive_diff(&paths, raw.to_owned());
        assert!(filtered.contains("+++ b/.env"));
        assert!(!filtered.contains("secret"));
        assert!(!filtered.contains("invalid"));
    }
}
