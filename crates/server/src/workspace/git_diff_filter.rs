//! Git diff / status 路径策略：文件头按 Git C 风格解码；`-z` 原始路径不反转义、不剥前缀。

use crate::workspace::external_files::PathPolicy;
use crate::workspace::traits::WorkspaceError;
use mesh_protocol::GitStatusFile;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

pub(super) struct RepoPaths {
    root: PathBuf,
    policy: PathPolicy,
    /// 单次 `RepoPaths` 生命周期内缓存已核验的多硬链接 `(dev, ino)` 结果，避免数百文件重复全盘扫描。
    #[cfg(unix)]
    inode_cache: RefCell<HashMap<(u64, u64), bool>>,
}

impl RepoPaths {
    pub(super) fn new(root: &Path, data: &Path) -> Self {
        Self {
            root: root.to_owned(),
            policy: PathPolicy::new(data),
            #[cfg(unix)]
            inode_cache: RefCell::new(HashMap::new()),
        }
    }

    pub(super) fn overlaps_data_dir(&self) -> bool {
        self.policy.overlaps_data_dir(&self.root)
    }

    fn is_sensitive_file_cached(&self, target: &Path) -> bool {
        if self.policy.is_sensitive(target) {
            return true;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let Ok(meta) = std::fs::symlink_metadata(target) else {
                return false;
            };
            if meta.file_type().is_symlink() || !meta.is_file() || meta.nlink() <= 1 {
                return false;
            }
            let key = (meta.dev(), meta.ino());
            if let Some(&hit) = self.inode_cache.borrow().get(&key) {
                return hit;
            }
            let sensitive = self.policy.is_sensitive_inode(&meta);
            self.inode_cache.borrow_mut().insert(key, sensitive);
            sensitive
        }
        #[cfg(not(unix))]
        {
            self.policy.is_sensitive_file(target)
        }
    }

    // 先查逻辑名再查真实目标与底层 inode，任一命中即拦截（覆盖软链与硬链接窃密）。
    pub(super) fn sensitive(&self, rel: &str) -> bool {
        if rel.is_empty() || rel == "/dev/null" {
            return false;
        }
        let joined = self.root.join(rel);
        self.is_sensitive_file_cached(&joined)
            || std::fs::canonicalize(&joined).is_ok_and(|path| self.is_sensitive_file_cached(&path))
    }

    /// 未跟踪文件只能取仓库内普通文件：复用 `O_NOFOLLOW`、逐级父目录、`(dev, ino)` 与敏感硬链接校验，杜绝 TOCTOU 软链绕过。
    pub(super) fn worktree_file(&self, rel: &str) -> Option<std::fs::File> {
        let canon_root = std::fs::canonicalize(&self.root).ok()?;
        self.policy
            .open_confined_regular_file(&canon_root, rel)
            .ok()
            .map(|(file, _)| file)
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

pub(super) fn unquote_git_path(raw: &str) -> Option<Cow<'_, str>> {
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

/// 引号内允许空格、转义引号和字面量 ` b/`，未加引号含多处 ` b/` 时返回首尾两种切分。
pub(super) fn split_header_pair(pair: &str) -> Option<Vec<(&str, &str)>> {
    if let Some(quoted) = pair.strip_prefix('"') {
        let mut escaped = false;
        for (i, byte) in quoted.bytes().enumerate() {
            if !escaped && byte == b'"' {
                let (left, rest) = pair.split_at(i + 2);
                let right = rest.strip_prefix(' ')?;
                return Some(vec![(left, right)]);
            }
            escaped = !escaped && byte == b'\\';
        }
        return None;
    }
    if let Some(pos) = pair.find(" \"") {
        return Some(vec![(&pair[..pos], &pair[pos + 1..])]);
    }
    let first = pair.find(" b/")?;
    let last = pair.rfind(" b/").unwrap_or(first);
    if first == last {
        Some(vec![(&pair[..first], &pair[first + 1..])])
    } else {
        Some(vec![
            (&pair[..first], &pair[first + 1..]),
            (&pair[..last], &pair[last + 1..]),
        ])
    }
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
                // 与 git.rs::decode_nul_records 统一：残缺或空源路径的 R/C 记录直接丢弃，严禁 fail-open。
                let Some(orig) = records.next().filter(|s| !s.is_empty()) else {
                    continue;
                };
                Some(orig)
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

/// 按 `diff --git` / `diff --cc` / `diff --combined` 分段遍历 diff 文本并保留 `should_drop` 返回 `false` 的分段（单一真源）。
pub(super) fn filter_diff_sections(
    raw: String,
    mut should_drop: impl FnMut(&str) -> bool,
) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut section = String::new();
    let mut in_section = false;
    for line in raw.split_inclusive('\n') {
        let starts = line.starts_with("diff --git ")
            || line.starts_with("diff --cc ")
            || line.starts_with("diff --combined ");
        if starts {
            if in_section && !should_drop(&section) {
                out.push_str(&section);
            }
            section.clear();
            in_section = true;
        }
        if in_section {
            section.push_str(line);
        }
    }
    if in_section && !should_drop(&section) {
        out.push_str(&section);
    }
    out
}

/// 扫描单个 diff 分段头部的所有路径令牌并交由 `pred(raw, prefixed)` 判定；`include_from` 控制是否检查 `rename from`/`copy from`。
pub(super) fn section_header_matches(
    section: &str,
    include_from: bool,
    mut pred: impl FnMut(&str, bool) -> bool,
) -> bool {
    for line in section.lines() {
        if line.starts_with("@@") || line == "GIT binary patch" {
            break;
        }
        if let Some(rest) = line
            .strip_prefix("diff --cc ")
            .or_else(|| line.strip_prefix("diff --combined "))
            .or_else(|| line.strip_prefix("rename to "))
            .or_else(|| line.strip_prefix("copy to "))
            .or_else(|| {
                include_from
                    .then(|| line.strip_prefix("rename from "))
                    .flatten()
            })
            .or_else(|| {
                include_from
                    .then(|| line.strip_prefix("copy from "))
                    .flatten()
            })
        {
            if pred(rest, false) {
                return true;
            }
        } else if let Some(rest) = line.strip_prefix("diff --git ") {
            let Some(splits) = split_header_pair(rest) else {
                return true;
            };
            if splits
                .into_iter()
                .any(|(left, right)| pred(left, true) || pred(right, true))
            {
                return true;
            }
        } else if let Some(rest) = line
            .strip_prefix("--- ")
            .or_else(|| line.strip_prefix("+++ "))
        {
            let clean = rest.split('\t').next().unwrap_or(rest);
            if pred(clean, true) {
                return true;
            }
        } else if let Some(rest) = line.strip_prefix("Binary files ")
            && let Some((left, right_all)) = rest.split_once(" and ")
        {
            let right = right_all.strip_suffix(" differ").unwrap_or(right_all);
            if pred(left, true) || pred(right, true) {
                return true;
            }
        }
    }
    false
}

/// 过滤 git diff / show 中涉及敏感凭据文件的分段。
pub(super) fn filter_sensitive_diff(paths: &RepoPaths, raw: String) -> String {
    filter_diff_sections(raw, |s| {
        section_header_matches(s, true, |tok, pre| paths.header_sensitive(tok, pre))
    })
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
    first_cand_in_commit: bool,
) -> Result<SingleFilePathspec, WorkspaceError> {
    let denied = || WorkspaceError::FileAccessDenied("禁止查看受保护的敏感凭据文件差异".into());
    let entries = parse_name_status_z(status_z);
    for (idx, cand) in candidates.iter().enumerate() {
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
        // 子目录候选 `[prefix/p, p]`：仅当 `prefix/p` 在目标提交树中确实存在时，说明用户查询的是提交内未改动的子目录同名文件，
        // 严禁继续回退匹配仓库根目录的 `p`；若 `prefix/p` 仅是工作区未跟踪文件，则允许命中提交内的根路径 `p`。
        if idx == 0 && candidates.len() > 1 && first_cand_in_commit {
            if paths.sensitive(cand) {
                return Err(denied());
            }
            return Ok(SingleFilePathspec::Untouched);
        }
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
    resolve_single_file_pathspec_with_commit_hint(repo_root, data_dir, status_z, candidates, false)
        .await
}

pub(super) async fn resolve_single_file_pathspec_with_commit_hint(
    repo_root: &Path,
    data_dir: &Path,
    status_z: String,
    candidates: Vec<String>,
    first_cand_in_commit: bool,
) -> Result<SingleFilePathspec, WorkspaceError> {
    with_repo_paths(repo_root, data_dir, move |paths| {
        resolve_single_file_from_name_status(paths, &status_z, &candidates, first_cand_in_commit)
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
    repo_prefix: Option<&str>,
    dirty_files: &[GitStatusFile],
) -> Vec<String> {
    let prefix = repo_prefix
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
    fn filters_hub_internal_sections_and_keeps_user_env_diff() {
        let data = Path::new("/tmp/mesh-data");
        let raw = concat!(
            "diff --cc secrets/hub.key\nindex 111,222..333\n+++ b/secrets/hub.key\n++HUB_SECRET=leaked\n",
            "diff --git a/my b/dir/secrets/token b/safe.txt\nrename from secrets/token\nrename to safe.txt\n--- a/secrets/token\n+++ b/safe.txt\n+HUB_RENAME=leaked\n",
            "diff --git a/.env b/.env\n--- a/.env\n+++ b/.env\n+APP_ENV=dev\n",
            "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n+pub fn ok() {}\n",
        )
        .to_owned();
        let filtered = filter_sensitive_diff(&RepoPaths::new(data, data), raw);
        assert!(!filtered.contains("HUB_SECRET=leaked") && !filtered.contains("HUB_RENAME=leaked"));
        assert!(filtered.contains("APP_ENV=dev") && filtered.contains("pub fn ok() {}"));
    }

    #[cfg(unix)]
    #[test]
    fn blocks_a_prefix_symlink_pointing_to_hub_secrets_and_allows_user_env() {
        let base = std::env::temp_dir().join(format!("mesh-diff-sym-{}", uuid::Uuid::new_v4()));
        let (data, repo) = (base.join("hub_data"), base.join("repo"));
        std::fs::create_dir_all(data.join("secrets")).expect("secrets");
        std::fs::create_dir_all(repo.join("a")).expect("repo/a");
        std::fs::write(data.join("secrets/hub.key"), "HUB_SECRET=real\n").expect("hub.key");
        std::fs::write(repo.join(".env"), "USER_ENV=ok\n").expect(".env");
        std::fs::write(repo.join("a/ok.txt"), "ok\n").expect("ok.txt");
        std::os::unix::fs::symlink(data.join("secrets/hub.key"), repo.join("a/link")).expect("sym");

        let paths = RepoPaths::new(&repo, &data);
        assert!(
            paths.sensitive("a/link")
                && paths.header_sensitive("a/a/link", true)
                && paths.header_sensitive("b/a/link", true)
        );
        assert!(!paths.sensitive(".env") && !paths.sensitive("a/ok.txt"));
        let diff = concat!(
            "diff --cc a/link\n++SECRET_CC\n",
            "diff --git a/safe.txt b/a/link\nrename from safe.txt\nrename to a/link\n+SECRET_RENAME\n",
            "diff --git a/a/link b/a/link\n--- a/a/link\n+++ b/a/link\n+SECRET_DIRECT\n",
            "diff --git a/a/ok.txt b/a/ok.txt\n--- a/a/ok.txt\n+++ b/a/ok.txt\n+ok_change\n",
        )
        .to_owned();
        let out = filter_sensitive_diff(&paths, diff);
        assert!(
            !out.contains("SECRET_CC")
                && !out.contains("SECRET_RENAME")
                && !out.contains("SECRET_DIRECT")
        );
        assert!(out.contains("ok_change"));
        let status: Vec<_> = parse_porcelain_z(
            " M a/link\0R  safe.txt\0a/link\0 M .env\0 M a/ok.txt\0",
            &paths,
        )
        .map(|e| e.path)
        .collect();
        assert_eq!(status, vec![".env", "a/ok.txt"]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn quoted_headers_and_porcelain_truncation_are_filtered() {
        let data = Path::new("/tmp/mesh-quoted-data");
        let paths = RepoPaths::new(data, data);
        let raw = concat!(
            "diff --git \"a/strange\\t\\\" b/ok\" \"b/strange\\t\\\" b/ok\"\n",
            "@@ -1 +1 @@\n--- a/secrets/hub.key\n+++ b/secrets/hub.key\n",
            "diff --git a/ok \"b/\\163ecrets/hub.key\"\n+hub_secret\n",
            "diff --git \"a/\\377\" b/other\n+invalid\n",
        );
        let filtered = filter_sensitive_diff(&paths, raw.to_owned());
        assert!(
            filtered.contains("+++ b/secrets/hub.key")
                && !filtered.contains("hub_secret")
                && !filtered.contains("invalid")
        );
        let input = "R  new1.txt\0\0C  copy1.txt\0\0R  new2.txt\0secrets/hub.key\0R  ok_new.txt\0ok_old.txt\0R  trunc.txt";
        let kept: Vec<_> = parse_porcelain_z(input, &paths).map(|e| e.path).collect();
        assert_eq!(kept, vec!["ok_new.txt"]);
    }
}
