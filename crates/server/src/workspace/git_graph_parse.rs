//! `git_graph` 纯解析辅助：分支计数、状态归一化（冲突态归一为 `"C"`）与提交装饰引用拆分。

use mesh_protocol::{GitCommitInfo, GitStatusFile};

use crate::workspace::git_diff_filter::{RepoPaths, parse_porcelain_z};
use crate::workspace::traits::WorkspaceError;

pub(in crate::workspace::git_graph) const MAX_DIFF_BYTES: usize = 256 * 1024;

pub(in crate::workspace) fn validate_sha(sha: &str) -> Result<&str, WorkspaceError> {
    let trimmed = sha.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.len() > 64
        || !trimmed.chars().all(|c| c.is_ascii_hexdigit())
    {
        return Err(WorkspaceError::InvalidPath(format!(
            "无效的提交哈希: {sha}"
        )));
    }
    Ok(trimmed)
}

pub(in crate::workspace) fn validate_ref_name(name: &str) -> Result<&str, WorkspaceError> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.contains("..")
        || trimmed.contains('\0')
        || trimmed.contains("@{")
        || trimmed.contains("^@")
        || trimmed.contains("^!")
        || trimmed.contains("^-")
        || trimmed
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b':' | b'?' | b'*' | b'[' | b'\\'))
        || trimmed == "refs/stash"
        || trimmed.starts_with("refs/stash/")
        || trimmed == "stash"
    {
        return Err(WorkspaceError::InvalidPath(format!("无效的分支名: {name}")));
    }
    Ok(trimmed)
}

pub(in crate::workspace) fn truncate_diff(raw: String) -> (String, bool) {
    let (prefix, cut) = crate::util::truncate_utf8_prefix(&raw, MAX_DIFF_BYTES);
    if cut {
        (prefix.to_owned(), true)
    } else {
        (raw, false)
    }
}

/// 获取工作区 `status --porcelain -z`：优先 `-uall`，若超 2 MiB 截断则降级 `--untracked-files=normal`
/// （再超限或失败时仅告警并安全保留已完整读取的前缀，绝不击穿整个 Git 图接口）。
pub(super) async fn resolve_graph_status_out(
    primary: Result<(String, bool), WorkspaceError>,
    fallback: impl std::future::Future<Output = Result<(String, bool), WorkspaceError>>,
) -> String {
    match primary {
        Ok((stdout, false)) => stdout,
        Ok((partial, true)) => {
            tracing::warn!("git status -uall 输出超过上限，降级为 --untracked-files=normal");
            match fallback.await {
                Ok((stdout, false)) => stdout,
                Ok((fallback_partial, true)) => {
                    tracing::warn!("git status --untracked-files=normal 仍超上限，仅保留完整前缀");
                    fallback_partial
                }
                Err(err) => {
                    tracing::warn!("降级读取 git status 失败，保留截断前缀: {err}");
                    partial
                }
            }
        }
        Err(err) => {
            tracing::warn!("读取 git status 失败，继续返回分支与提交图: {err}");
            String::new()
        }
    }
}

/// 生成单文件提交详情查询的候选路径及是否启用“首候选存在则禁止回退”守卫。
pub(super) fn build_commit_file_candidates(prefix: Option<&str>, p: &str) -> (Vec<String>, bool) {
    let mut candidates = Vec::with_capacity(2);
    let mut check_first = false;
    if let Some(pref) = prefix.filter(|s| !s.is_empty()) {
        let prefixed = format!("{pref}/{p}");
        if p.starts_with(&format!("{pref}/")) {
            candidates.push(p.to_owned());
            candidates.push(prefixed);
        } else {
            candidates.push(prefixed);
            candidates.push(p.to_owned());
            check_first = true;
        }
    } else {
        candidates.push(p.to_owned());
    }
    (candidates, check_first)
}

pub(super) fn parse_track_counts(track: &str) -> (u32, u32) {
    let mut ahead = 0u32;
    let mut behind = 0u32;
    let inner = track.trim().trim_start_matches('[').trim_end_matches(']');
    for part in inner.split(',') {
        let p = part.trim();
        if let Some(n) = p.strip_prefix("ahead ") {
            ahead = n.trim().parse().unwrap_or(0);
        } else if let Some(n) = p.strip_prefix("behind ") {
            behind = n.trim().parse().unwrap_or(0);
        }
    }
    (ahead, behind)
}

pub(in crate::workspace) fn parse_status_files_z(
    status_out: &str,
    paths: &RepoPaths,
) -> Vec<GitStatusFile> {
    let mut files = Vec::new();
    for entry in parse_porcelain_z(status_out, paths) {
        let path = entry.path.to_owned();
        if entry.x == '?' && entry.y == '?' {
            files.push(GitStatusFile {
                path,
                status: "?".into(),
                staged: false,
            });
            continue;
        }
        // 与 files_git::classify_xy 对齐：冲突态（UU/AA/DD/AU/UA/DU/UD）归一为单条 "C"。
        if matches!(
            (entry.x, entry.y),
            ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D')
        ) {
            files.push(GitStatusFile {
                path,
                status: "C".into(),
                staged: false,
            });
            continue;
        }
        if entry.x != ' ' {
            files.push(GitStatusFile {
                path: path.clone(),
                status: entry.x.to_string(),
                staged: true,
            });
        }
        if entry.y != ' ' {
            files.push(GitStatusFile {
                path,
                status: entry.y.to_string(),
                staged: false,
            });
        }
    }
    files
}

/// 按 `%(decorate:prefix=,suffix=,separator=%x1f)` 的 `\x1f` 分隔符拆分引用名，避免含逗号分支/标签名（如 `feat,v1`）被截断。
pub(super) fn parse_commits(log_out: &str) -> Vec<GitCommitInfo> {
    let lines: Vec<&str> = log_out
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut commits = Vec::new();
    for fields in lines.as_chunks::<7>().0 {
        let sha = fields[0].trim().to_owned();
        if sha.is_empty() {
            continue;
        }
        let short_sha = fields[1].trim().to_owned();
        let parents = fields[2]
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect();
        let timestamp = fields[3]
            .trim()
            .parse::<i64>()
            .unwrap_or(0)
            .saturating_mul(1000);
        let refs = fields[4]
            .split('\x1f')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.strip_prefix("HEAD -> ").unwrap_or(s).to_owned())
            .collect();
        let author = fields[5].trim().to_owned();
        let message = fields[6].trim().to_owned();
        commits.push(GitCommitInfo {
            sha,
            short_sha,
            parents,
            author,
            timestamp,
            message,
            refs,
        });
    }
    commits
}
