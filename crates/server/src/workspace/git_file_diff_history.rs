//! 历史提交区间与最近提交单文件 Diff 回退查询（支持重命名安全过滤与 Merge 第一父分支展开）。

use std::path::Path;

use mesh_protocol::GitDiffCommitRef;

use crate::workspace::git::{run_git, run_git_bounded, run_git_stdout};
use crate::workspace::git_diff_filter::{SingleFilePathspec, resolve_single_file_pathspec};
use crate::workspace::git_graph::{filtered_diff, validate_sha};
use crate::workspace::traits::WorkspaceError;

async fn read_commit_meta(
    repo_root: &Path,
    sha: &str,
    base_sha: Option<&str>,
) -> Option<GitDiffCommitRef> {
    let out = run_git(repo_root, &["show", "-s", "--format=%H%x1f%h%x1f%s", sha])
        .await
        .ok()?;
    if !out.ok {
        return None;
    }
    let fields: Vec<&str> = out.stdout.trim().splitn(3, '\x1f').collect();
    if fields.len() < 3 {
        return None;
    }
    let full_sha = fields[0].trim().to_owned();
    let short_sha = fields[1].trim().to_owned();
    let message = fields[2].trim().to_owned();
    if full_sha.is_empty() {
        return None;
    }
    let (base_short_sha, commit_count) = match base_sha {
        Some(base) if base != full_sha => {
            let range = format!("{base}..{full_sha}");
            let count = run_git(repo_root, &["rev-list", "--count", &range])
                .await
                .ok()
                .filter(|r| r.ok)
                .and_then(|r| r.stdout.trim().parse::<u32>().ok())
                .unwrap_or(1)
                .max(1);
            let base_short = (count > 1).then(|| base.chars().take(7).collect::<String>());
            (base_short, count)
        }
        _ => (None, 1),
    };
    Some(GitDiffCommitRef {
        sha: full_sha,
        short_sha,
        message,
        base_short_sha,
        commit_count,
    })
}

pub(super) async fn load_turn_commit_diff(
    repo_root: &Path,
    data_dir: &Path,
    repo_rel: &str,
    base_sha: Option<&str>,
    head_sha: &str,
) -> Result<Option<(String, bool, GitDiffCommitRef)>, WorkspaceError> {
    let head = match validate_sha(head_sha) {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };
    let base = match base_sha.filter(|s| !s.trim().is_empty()) {
        Some(raw) => match validate_sha(raw) {
            Ok(s) if s != head => Some(s),
            _ => None,
        },
        None => None,
    };
    let Some(meta) = read_commit_meta(repo_root, head, base).await else {
        return Ok(None);
    };
    let status_z = if let Some(b) = base {
        run_git_stdout(repo_root, &["diff", "-M", "--name-status", "-z", b, head]).await?
    } else {
        run_git_stdout(
            repo_root,
            &[
                "show",
                "-m",
                "--first-parent",
                "-M",
                "--name-status",
                "-z",
                "--format=",
                head,
            ],
        )
        .await?
    };
    let spec =
        resolve_single_file_pathspec(repo_root, data_dir, status_z, vec![repo_rel.to_owned()])
            .await?;
    if matches!(spec, SingleFilePathspec::Untouched) {
        return Ok(None);
    }
    let mut args = vec!["--literal-pathspecs"];
    if let Some(b) = base {
        args.extend(["diff", "--no-ext-diff", "--no-textconv"]);
        if matches!(spec, SingleFilePathspec::Renamed { .. }) {
            args.push("-M");
        }
        args.extend([b, head, "--"]);
    } else {
        args.extend([
            "show",
            "-m",
            "--first-parent",
            "--format=",
            "--patch",
            "--no-ext-diff",
            "--no-textconv",
        ]);
        if matches!(spec, SingleFilePathspec::Renamed { .. }) {
            args.push("-M");
        }
        args.extend([head, "--"]);
    }
    match &spec {
        SingleFilePathspec::Single(target) => args.push(target.as_str()),
        SingleFilePathspec::Renamed { old_path, new_path } => {
            args.push(old_path.as_str());
            args.push(new_path.as_str());
        }
        SingleFilePathspec::Untouched => return Ok(None),
    }
    let out = run_git(repo_root, &args).await?;
    if !out.ok {
        return Ok(None);
    }
    let (diff, truncated) = filtered_diff(repo_root, data_dir, out.stdout).await?;
    if !diff.trim().is_empty() || out.truncated {
        return Ok(Some((diff, out.truncated || truncated, meta)));
    }
    Ok(None)
}

pub(super) async fn load_last_commit_diff(
    repo_root: &Path,
    data_dir: &Path,
    repo_rel: &str,
) -> Result<Option<(String, bool, GitDiffCommitRef)>, WorkspaceError> {
    let log_out = run_git(
        repo_root,
        &[
            "--literal-pathspecs",
            "log",
            "-m",
            "--first-parent",
            "-n",
            "1",
            "--format=%H%x1f%h%x1f%s",
            "--",
            repo_rel,
        ],
    )
    .await?;
    if !log_out.ok || log_out.stdout.trim().is_empty() {
        return Ok(None);
    }
    let fields: Vec<&str> = log_out.stdout.trim().splitn(3, '\x1f').collect();
    if fields.len() < 3 {
        return Ok(None);
    }
    let sha = fields[0].trim().to_owned();
    let short_sha = fields[1].trim().to_owned();
    let message = fields[2].trim().to_owned();
    if sha.is_empty() {
        return Ok(None);
    }
    let status_z = run_git_stdout(
        repo_root,
        &[
            "show",
            "-m",
            "--first-parent",
            "-M",
            "--name-status",
            "-z",
            "--format=",
            sha.as_str(),
        ],
    )
    .await?;
    let spec =
        resolve_single_file_pathspec(repo_root, data_dir, status_z, vec![repo_rel.to_owned()])
            .await?;
    let mut args = vec![
        "--literal-pathspecs",
        "show",
        "-m",
        "--first-parent",
        "--format=",
        "--patch",
        "--no-ext-diff",
        "--no-textconv",
    ];
    match &spec {
        SingleFilePathspec::Untouched => return Ok(None),
        SingleFilePathspec::Single(target) => {
            args.extend([sha.as_str(), "--", target.as_str()]);
        }
        SingleFilePathspec::Renamed { old_path, new_path } => {
            args.extend([
                "-M",
                sha.as_str(),
                "--",
                old_path.as_str(),
                new_path.as_str(),
            ]);
        }
    }
    let (raw, capped) = run_git_bounded(repo_root, &args).await?;
    let (diff, truncated) = filtered_diff(repo_root, data_dir, raw).await?;
    Ok(Some((
        diff,
        capped || truncated,
        GitDiffCommitRef {
            sha,
            short_sha,
            message,
            base_short_sha: None,
            commit_count: 1,
        },
    )))
}
