//! 工作区 `.gitignore` 感知模糊快搜：Git 仓优先使用 `git ls-files` 原生忽略规则，非 Git 目录走轻量 `.gitignore` 遍历回落。

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mesh_protocol::FileSearchMatch;

use super::external_files::{self, PathPolicy};
use super::file_content::is_probably_binary;
use super::files::to_slash_path;
use super::git::{repo_relative_prefix_async, resolve_repo_root_with_timeout, run_git_io};

#[path = "file_search_glob.rs"]
mod glob;
use glob::glob_match;

pub(super) const MAX_SEARCH_MATCHES: usize = 120;
pub(super) const MAX_SEARCH_FILE_BYTES: u64 = 512 * 1024;
const MAX_WALK_FILES: usize = 6_000;
const MAX_NON_GIT_CANDIDATES: usize = 32_000;
const MAX_WALK_ENTRIES: usize = 64_000;
const MAX_PREVIEW_CHARS: usize = 200;
const GIT_SEARCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

const IGNORED_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".venv",
    "__pycache__",
];

/// 将原始文本拆分为小写字符串与逐字符对齐的 `(小写字符, 原始字符)` 表，避免变长大小写转换引发跨串字节偏移越界。
fn build_lower_aligned(raw: &str) -> (String, Vec<(char, char)>) {
    let mut lower = String::with_capacity(raw.len());
    let mut pairs = Vec::with_capacity(raw.len());
    for orig in raw.chars() {
        for lc in orig.to_lowercase() {
            lower.push(lc);
            pairs.push((lc, orig));
        }
    }
    (lower, pairs)
}

/// 计算查询串对相对路径的模糊匹配得分（越大越靠前；`None` 表示未命中）。
/// 支持完整子串加权与跨段子序列匹配（如 `gittab` 命中 `GitTab.tsx`）。
fn fuzzy_score_with_chars(
    rel_path: &str,
    needle_lower: &str,
    needle_chars: &[char],
) -> Option<i32> {
    if needle_lower.is_empty() || needle_chars.is_empty() {
        return None;
    }
    let (path_lower, path_pairs) = build_lower_aligned(rel_path);
    // `base_lower` 与 `base_pairs` 直接切片自 `path_lower`/`path_pairs` 尾部，消除每条路径的二次小写分配。
    let base_byte_offset = path_lower.rfind('/').map_or(0, |i| i + 1);
    let base_lower = &path_lower[base_byte_offset..];
    let base_char_offset = path_pairs
        .iter()
        .rposition(|&(_, orig)| orig == '/')
        .map_or(0, |i| i + 1);
    let base_pairs = &path_pairs[base_char_offset..];

    let length_penalty = (rel_path.len().min(200) as i32) / 2;
    let base_penalty = base_lower.len().min(100) as i32;

    if base_lower == needle_lower {
        return Some(10_000 - length_penalty);
    }
    if base_lower.starts_with(needle_lower) {
        return Some(8_000 - base_penalty * 2 - length_penalty);
    }
    if let Some(pos) = base_lower.find(needle_lower) {
        let char_pos = base_lower[..pos].chars().count();
        let boundary = is_word_boundary(base_pairs, char_pos);
        return Some(
            6_000 + if boundary { 400 } else { 0 } - (char_pos as i32) * 3 - length_penalty,
        );
    }
    if let Some(pos) = path_lower.find(needle_lower) {
        let char_pos = path_lower[..pos].chars().count();
        let boundary = is_word_boundary(&path_pairs, char_pos);
        return Some(
            4_500 + if boundary { 300 } else { 0 } - (char_pos as i32) * 2 - length_penalty,
        );
    }
    if let Some(score) = subsequence_score(base_pairs, needle_chars) {
        return Some(2_500 + score - length_penalty);
    }
    subsequence_score(&path_pairs, needle_chars).map(|score| 1_000 + score - length_penalty)
}

#[cfg(test)]
pub(super) fn fuzzy_score(rel_path: &str, needle_lower: &str) -> Option<i32> {
    let needle_chars: Vec<char> = needle_lower.chars().collect();
    fuzzy_score_with_chars(rel_path, needle_lower, &needle_chars)
}

fn is_word_boundary(pairs: &[(char, char)], char_idx: usize) -> bool {
    if char_idx == 0 {
        return true;
    }
    let prev = pairs.get(char_idx - 1).map(|&(_, orig)| orig);
    let cur = pairs.get(char_idx).map(|&(_, orig)| orig);
    matches!(prev, Some('/' | '_' | '-' | '.' | ' '))
        || matches!((prev, cur), (Some(p), Some(c)) if p.is_ascii_lowercase() && c.is_ascii_uppercase())
}

fn subsequence_score(pairs: &[(char, char)], needle: &[char]) -> Option<i32> {
    let mut ni = 0usize;
    let mut score = 0i32;
    let mut last_match: Option<usize> = None;
    let mut prev_char: Option<char> = None;
    for (ci, &(lc, orig)) in pairs.iter().enumerate() {
        if ni >= needle.len() {
            break;
        }
        if lc == needle[ni] {
            score += 10;
            if last_match == Some(ci.saturating_sub(1)) {
                score += 16;
            }
            if ci == 0
                || matches!(prev_char, Some('/' | '_' | '-' | '.' | ' '))
                || matches!(prev_char, Some(p) if p.is_ascii_lowercase() && orig.is_ascii_uppercase())
            {
                score += 14;
            }
            if let Some(prev) = last_match {
                let gap = (ci - prev).saturating_sub(1) as i32;
                score -= gap.min(20);
            }
            last_match = Some(ci);
            ni += 1;
        }
        prev_char = Some(orig);
    }
    (ni == needle.len()).then_some(score)
}

/// 简易 `.gitignore` 规则集（仅用于非 Git 目录回落，零新增外部 crate）。
#[derive(Clone, Default)]
struct SimpleIgnore {
    rules: Vec<IgnoreRule>,
}

#[derive(Clone)]
struct IgnoreRule {
    /// 规则所在 `.gitignore` 相对搜索根目录的前缀（根目录为空字符串）。
    base_rel: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
    pattern: String,
}

impl SimpleIgnore {
    fn with_dir(&self, root: &Path, dir: &Path) -> Self {
        const MAX_GITIGNORE_BYTES: u64 = 128 * 1024;
        const MAX_IGNORE_RULES: usize = 2048;
        if self.rules.len() >= MAX_IGNORE_RULES {
            return self.clone();
        }
        let path = dir.join(".gitignore");
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return self.clone();
        };
        if meta.file_type().is_symlink()
            || !meta.file_type().is_file()
            || meta.len() > MAX_GITIGNORE_BYTES
        {
            return self.clone();
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        external_files::apply_no_follow_nonblock(&mut options);
        let Ok(file) = options.open(&path) else {
            return self.clone();
        };
        let Ok(after) = file.metadata() else {
            return self.clone();
        };
        if !after.is_file()
            || after.len() > MAX_GITIGNORE_BYTES
            || !crate::fs_util::same_file_identity(&meta, &after)
        {
            return self.clone();
        }
        let mut raw = Vec::new();
        if file
            .take(MAX_GITIGNORE_BYTES + 1)
            .read_to_end(&mut raw)
            .is_err()
            || raw.len() as u64 > MAX_GITIGNORE_BYTES
        {
            return self.clone();
        }
        let Ok(text) = String::from_utf8(raw) else {
            return self.clone();
        };
        let base_rel = dir
            .strip_prefix(root)
            .ok()
            .and_then(to_slash_path)
            .unwrap_or_default();
        let mut next = self.clone();
        for line in text.lines() {
            if next.rules.len() >= MAX_IGNORE_RULES {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let (negated, rest) = trimmed
                .strip_prefix('!')
                .map_or((false, trimmed), |r| (true, r));
            let dir_only = rest.ends_with('/');
            let rest = rest.trim_end_matches('/');
            let (anchored, pat) = rest
                .strip_prefix('/')
                .map_or((rest.contains('/'), rest), |r| (true, r));
            if pat.is_empty() {
                continue;
            }
            next.rules.push(IgnoreRule {
                base_rel: base_rel.clone(),
                negated,
                dir_only,
                anchored,
                pattern: pat.to_owned(),
            });
        }
        next
    }

    fn is_ignored(&self, rel: &str, name: &str, is_dir: bool) -> bool {
        let mut ignored = false;
        let normalized = rel.trim_start_matches("./");
        for rule in &self.rules {
            if rule.dir_only && !is_dir {
                continue;
            }
            let scoped_rel = if rule.base_rel.is_empty() {
                normalized
            } else if let Some(rest) = normalized
                .strip_prefix(rule.base_rel.as_str())
                .and_then(|s| s.strip_prefix('/'))
            {
                rest
            } else {
                continue;
            };
            let target = if rule.anchored { scoped_rel } else { name };
            if glob_match(&rule.pattern, target) {
                ignored = !rule.negated;
            }
        }
        ignored
    }
}

/// 统一执行 `.gitignore` 感知的文件名模糊快搜 + 正文检索。
pub(super) async fn search_workspace(
    canon_root: PathBuf,
    policy: Arc<PathPolicy>,
    needle: String,
) -> Result<Vec<FileSearchMatch>, std::io::Error> {
    let git_candidates = list_git_files(&canon_root).await;
    tokio::task::spawn_blocking(move || {
        let files = git_candidates.unwrap_or_else(|| walk_non_git_files(&canon_root, &policy));
        rank_and_search(&canon_root, &policy, files, &needle)
    })
    .await
    .map_err(std::io::Error::other)
}

/// 在 Git 仓库内利用 `git ls-files` 原生遵守全部 `.gitignore` / `.git/info/exclude` / 全局排除规则。
async fn list_git_files(canon_root: &Path) -> Option<Vec<String>> {
    let repo_root = resolve_repo_root_with_timeout(canon_root, GIT_SEARCH_TIMEOUT)
        .await
        .ok()
        .flatten()?;
    let (canon_repo, prefix) = repo_relative_prefix_async(&repo_root, canon_root).await?;
    let mut args = vec![
        "--literal-pathspecs",
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ];
    if !prefix.is_empty() {
        args.push("--");
        args.push(&prefix);
    }
    let out = run_git_io(&canon_repo, &args, None, GIT_SEARCH_TIMEOUT)
        .await
        .ok()?;
    if !out.ok {
        return None;
    }
    let strip_prefix = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}/")
    };
    let mut files = Vec::new();
    for raw in out.stdout.split('\0') {
        if raw.is_empty() {
            continue;
        }
        let rel = if strip_prefix.is_empty() {
            raw
        } else if let Some(rest) = raw.strip_prefix(&strip_prefix) {
            rest
        } else {
            continue;
        };
        if !rel.is_empty() {
            files.push(rel.to_owned());
        }
    }
    Some(files)
}

fn multi_hardlink_inode(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        (meta.is_file() && meta.nlink() > 1).then(|| (meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

/// 零分配 ASCII 大小写不敏感子串匹配（`needle_ascii_lower` 必须已为全小写 ASCII 字节）。
fn contains_ascii_case_insensitive(haystack: &[u8], needle_ascii_lower: &[u8]) -> bool {
    let n = needle_ascii_lower.len();
    if n == 0 {
        return true;
    }
    if haystack.len() < n {
        return false;
    }
    let first = needle_ascii_lower[0];
    let last_start = haystack.len() - n;
    for i in 0..=last_start {
        if haystack[i].to_ascii_lowercase() == first
            && haystack[i..i + n].eq_ignore_ascii_case(needle_ascii_lower)
        {
            return true;
        }
    }
    false
}

/// 非 Git 目录回落：遵循各级 `.gitignore` 与常见产物目录，严禁越界软链与敏感文件（多硬链接汇总后单次批量核验）。
fn walk_non_git_files(root: &Path, policy: &PathPolicy) -> Vec<String> {
    let mut out = Vec::new();
    let mut hardlinks: Vec<(String, (u64, u64))> = Vec::new();
    let mut stack = vec![(root.to_path_buf(), SimpleIgnore::default())];
    let mut remaining = MAX_WALK_ENTRIES;
    while let Some((dir, parent_ignore)) = stack.pop() {
        if out.len() + hardlinks.len() >= MAX_NON_GIT_CANDIDATES || remaining == 0 {
            break;
        }
        let ignore = parent_ignore.with_dir(root, &dir);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries
            .take(remaining)
            .inspect(|_| remaining -= 1)
            .filter_map(|e| e.ok().map(|x| x.path()))
            .collect();
        children.sort();
        for path in children {
            if out.len() + hardlinks.len() >= MAX_NON_GIT_CANDIDATES {
                break;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name == ".git" {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let Some(rel) = path.strip_prefix(root).ok().and_then(to_slash_path) else {
                continue;
            };
            if meta.is_dir() {
                if !IGNORED_DIRS.contains(&name) && !ignore.is_ignored(&rel, name, true) {
                    stack.push((path, ignore.clone()));
                }
                continue;
            }
            if !meta.is_file() || ignore.is_ignored(&rel, name, false) || policy.is_sensitive(&path)
            {
                continue;
            }
            if let Some(inode) = multi_hardlink_inode(&meta) {
                hardlinks.push((rel, inode));
            } else {
                out.push(rel);
            }
        }
    }
    if !hardlinks.is_empty() {
        #[cfg(unix)]
        let blocked = {
            let inodes: Vec<(u64, u64)> = hardlinks.iter().map(|(_, id)| *id).collect();
            policy.find_sensitive_inodes(&inodes)
        };
        #[cfg(not(unix))]
        let blocked: HashSet<(u64, u64)> = HashSet::new();
        for (rel, inode) in hardlinks {
            if !blocked.contains(&inode) {
                out.push(rel);
            }
        }
    }
    out
}

fn rank_and_search(
    root: &Path,
    policy: &PathPolicy,
    files: Vec<String>,
    needle: &str,
) -> Vec<FileSearchMatch> {
    let needle_chars: Vec<char> = needle.chars().collect();
    let mut ranked: Vec<(Option<i32>, String)> = files
        .into_iter()
        .map(|rel| (fuzzy_score_with_chars(&rel, needle, &needle_chars), rel))
        .collect();
    ranked.sort_by(|a, b| match (a.0, b.0) {
        (Some(sa), Some(sb)) => sb.cmp(&sa).then_with(|| a.1.cmp(&b.1)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    ranked.truncate(MAX_WALK_FILES);

    // 1. 逐项快速核验路径边界与普通文件类型，将全部 `nlink > 1` 候选汇聚到单次 `find_sensitive_inodes` 批量扫描；
    //    若已凑齐 MAX_SEARCH_MATCHES 条确定安全的非硬链文件名命中，直接早停（content_cap == 0）。
    type VerifiedCandidate = (Option<i32>, String, u64, Option<(u64, u64)>);
    let mut verified: Vec<VerifiedCandidate> = Vec::new();
    let mut hardlink_inodes: Vec<(u64, u64)> = Vec::new();
    let mut guaranteed_name_hits = 0usize;
    for (score, rel) in ranked {
        let Ok(meta) = policy.verify_confined_regular_file_fast(root, &rel) else {
            continue;
        };
        let hl = multi_hardlink_inode(&meta);
        if let Some(id) = hl {
            hardlink_inodes.push(id);
        } else if score.is_some() {
            guaranteed_name_hits += 1;
        }
        verified.push((score, rel, meta.len(), hl));
        if guaranteed_name_hits >= MAX_SEARCH_MATCHES {
            break;
        }
    }

    #[cfg(unix)]
    let blocked_inodes = if hardlink_inodes.is_empty() {
        HashSet::new()
    } else {
        policy.find_sensitive_inodes(&hardlink_inodes)
    };
    #[cfg(not(unix))]
    let blocked_inodes: HashSet<(u64, u64)> = HashSet::new();

    let safe_inodes: HashSet<(u64, u64)> = hardlink_inodes
        .into_iter()
        .filter(|id| !blocked_inodes.contains(id))
        .collect();

    let mut results: Vec<FileSearchMatch> = Vec::new();
    let mut safe_files: Vec<String> = Vec::new();
    for (score, rel, len, hl) in verified {
        if hl.is_some_and(|id| blocked_inodes.contains(&id)) {
            continue;
        }
        if score.is_some() && results.len() < MAX_SEARCH_MATCHES {
            results.push(FileSearchMatch {
                path: rel.clone(),
                line: None,
                preview: None,
            });
        }
        if len <= MAX_SEARCH_FILE_BYTES {
            safe_files.push(rel);
        }
    }

    let content_cap = MAX_SEARCH_MATCHES.saturating_sub(results.len());
    if content_cap == 0 {
        return results;
    }

    let ascii_needle = needle.is_ascii().then_some(needle.as_bytes());
    let mut content_matches: Vec<FileSearchMatch> = Vec::new();
    let mut bytes = Vec::new();
    for rel in safe_files {
        if content_matches.len() >= content_cap {
            break;
        }
        // 正文读取阶段现场以 O_NOFOLLOW + 逐级父目录 + (dev, ino) + 批量缓存硬链校验单轮受限打开。
        let Ok((file, meta)) =
            policy.open_confined_regular_file_with_safe_inodes(root, &rel, &safe_inodes)
        else {
            continue;
        };
        if meta.len() > MAX_SEARCH_FILE_BYTES {
            continue;
        }
        bytes.clear();
        if file
            .take(MAX_SEARCH_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() as u64 > MAX_SEARCH_FILE_BYTES
            || is_probably_binary(&bytes)
        {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        if let Some(asc) = ascii_needle
            && !contains_ascii_case_insensitive(text.as_bytes(), asc)
        {
            continue;
        }
        for (idx, line) in text.lines().enumerate() {
            let matched = match ascii_needle {
                Some(asc) => contains_ascii_case_insensitive(line.as_bytes(), asc),
                None => line.to_lowercase().contains(needle),
            };
            if matched {
                let trimmed = line.trim();
                let preview: String = trimmed.chars().take(MAX_PREVIEW_CHARS).collect();
                content_matches.push(FileSearchMatch {
                    path: rel.clone(),
                    line: Some((idx + 1) as u32),
                    preview: Some(preview),
                });
                if content_matches.len() >= content_cap {
                    break;
                }
            }
        }
    }
    results.extend(content_matches);
    results.truncate(MAX_SEARCH_MATCHES);
    results
}

#[cfg(test)]
#[path = "file_search_tests.rs"]
mod tests;
