//! 第 5 期 Git 提交图与单次提交详情查询（纯只读操作，复用 `git.rs` 安全子进程执行器）。

use std::path::Path;

use mesh_protocol::{GitBranchInfo, GitCommitDetail, GitCommitInfo, GitFileChange};

use crate::workspace::git::run_git_stdout as run_git;
use crate::workspace::traits::{GitGraphData, WorkspaceError};

const MAX_COMMITS_LIMIT: u32 = 200;
const MAX_DIFF_BYTES: usize = 128 * 1024;

fn validate_sha(sha: &str) -> Result<&str, WorkspaceError> {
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

/// 读取当前目录所在仓库的分支列表、未提交文件数与拓扑提交图。
pub(super) async fn load_git_graph(dir: &Path, limit: u32) -> Result<GitGraphData, WorkspaceError> {
    let max_n = limit.clamp(1, MAX_COMMITS_LIMIT).to_string();

    let status_out = run_git(dir, &["status", "--porcelain"]).await?;
    let dirty_count = status_out
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count() as u32;

    let branch_out = run_git(
        dir,
        &[
            "branch",
            "--format=%(HEAD)\t%(refname:short)\t%(objectname:short)",
        ],
    )
    .await
    .unwrap_or_default();

    let mut current_branch = None;
    let mut branches = Vec::new();
    for line in branch_out.lines() {
        let mut parts = line.split('\t');
        let head = parts.next().unwrap_or("").trim();
        let name = parts.next().unwrap_or("").trim();
        let sha = parts.next().unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let current = head == "*";
        if current {
            current_branch = Some(name.to_owned());
        }
        branches.push(GitBranchInfo {
            name: name.to_owned(),
            current,
            head_sha: sha.to_owned(),
        });
    }

    // 空仓库（尚无任何 commit）直接返回空提交图，避免 `git log` 报错。
    let log_out = match run_git(
        dir,
        &[
            "log",
            "--all",
            "--topo-order",
            "-n",
            &max_n,
            "--format=%H%x1f%h%x1f%P%x1f%an%x1f%at%x1f%s%x1f%D%x1e",
        ],
    )
    .await
    {
        Ok(out) => out,
        Err(WorkspaceError::Git(msg))
            if msg.contains("does not have any commits yet")
                || msg.contains("unknown revision") =>
        {
            return Ok(GitGraphData {
                current_branch,
                dirty_count,
                branches,
                commits: Vec::new(),
            });
        }
        Err(err) => return Err(err),
    };

    let mut commits = Vec::new();
    for rec in log_out.split('\x1e') {
        let trimmed = rec.trim();
        if trimmed.is_empty() {
            continue;
        }
        let fields: Vec<&str> = trimmed.split('\x1f').collect();
        if fields.len() < 6 {
            continue;
        }
        let sha = fields[0].trim().to_owned();
        if sha.is_empty() {
            continue;
        }
        let short_sha = fields[1].trim().to_owned();
        let parents = fields[2]
            .split_whitespace()
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        let author = fields[3].trim().to_owned();
        let timestamp = fields[4].trim().parse::<i64>().unwrap_or(0) * 1000;
        let message = fields[5].trim().to_owned();
        let refs = fields
            .get(6)
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.strip_prefix("HEAD -> ").unwrap_or(s).to_owned())
                    .collect()
            })
            .unwrap_or_default();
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

    Ok(GitGraphData {
        current_branch,
        dirty_count,
        branches,
        commits,
    })
}

/// 读取单次提交的作者、时间、完整消息、变更文件列表与有界 diff 原文。
pub(super) async fn load_git_commit_detail(
    dir: &Path,
    sha: &str,
) -> Result<GitCommitDetail, WorkspaceError> {
    let sha = validate_sha(sha)?;
    let meta_out = run_git(dir, &["show", "-s", "--format=%H%x1f%an%x1f%at%x1f%B", sha]).await?;
    let fields: Vec<&str> = meta_out.splitn(4, '\x1f').collect();
    if fields.len() < 4 {
        return Err(WorkspaceError::Git("解析提交元信息失败".into()));
    }
    let full_sha = fields[0].trim().to_owned();
    let author = fields[1].trim().to_owned();
    let timestamp = fields[2].trim().parse::<i64>().unwrap_or(0) * 1000;
    let message = fields[3].trim().to_owned();

    let status_out = run_git(dir, &["show", "--name-status", "--format=", sha])
        .await
        .unwrap_or_default();
    let mut status_map = std::collections::HashMap::new();
    for line in status_out.lines() {
        let mut parts = line.split('\t');
        let st = parts.next().unwrap_or("").trim();
        let path = parts.next_back().unwrap_or("").trim();
        if !st.is_empty() && !path.is_empty() {
            status_map.insert(
                path.to_owned(),
                st.chars().next().unwrap_or('M').to_string(),
            );
        }
    }

    let numstat_out = run_git(dir, &["show", "--numstat", "--format=", sha])
        .await
        .unwrap_or_default();
    let mut files = Vec::new();
    for line in numstat_out.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let additions = parts[0].trim().parse::<u32>().unwrap_or(0);
        let deletions = parts[1].trim().parse::<u32>().unwrap_or(0);
        let path = parts[2].trim().to_owned();
        let status = status_map
            .get(&path)
            .cloned()
            .unwrap_or_else(|| "M".to_owned());
        files.push(GitFileChange {
            path,
            status,
            additions,
            deletions,
        });
    }

    let raw_diff = run_git(dir, &["show", "--format=", "--patch", sha])
        .await
        .unwrap_or_default();
    let (diff, truncated) = if raw_diff.len() > MAX_DIFF_BYTES {
        let mut end = MAX_DIFF_BYTES;
        while end > 0 && !raw_diff.is_char_boundary(end) {
            end -= 1;
        }
        (raw_diff[..end].to_owned(), true)
    } else {
        (raw_diff, false)
    };

    Ok(GitCommitDetail {
        sha: full_sha,
        author,
        timestamp,
        message,
        files,
        diff,
        truncated,
    })
}
