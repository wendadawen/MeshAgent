//! 历史提交区间与最近提交单文件 Diff 回退查询（支持重命名安全过滤与 Merge 第一父分支展开）。

use std::path::Path;

use mesh_protocol::GitDiffCommitRef;

use crate::workspace::git::run_git;
use crate::workspace::git_diff_filter::{SingleFilePathspec, resolve_single_file_pathspec};
use crate::workspace::git_graph::{
    ensure_truncated_fallback_safe, filtered_diff, load_commit_single_file_diff,
    push_single_file_args, validate_sha,
};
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
    let Some(b) = base else {
        let diff_res = match load_commit_single_file_diff(
            repo_root,
            data_dir,
            head,
            vec![repo_rel.to_owned()],
        )
        .await
        {
            Ok(res) => res,
            Err(WorkspaceError::FileAccessDenied(msg)) => {
                return Err(WorkspaceError::FileAccessDenied(msg));
            }
            Err(WorkspaceError::Git(_)) => return Ok(None),
            Err(err) => return Err(err),
        };
        let Some((diff, truncated)) = diff_res else {
            return Ok(None);
        };
        return if !diff.trim().is_empty() || truncated {
            Ok(Some((diff, truncated, meta)))
        } else {
            Ok(None)
        };
    };
    // 过期或已改写的 base_sha 会导致 git diff 返回非零，此时静默返回 None 以回退到最近提交 Diff。
    let status_out = run_git(repo_root, &["diff", "-M", "--name-status", "-z", b, head]).await?;
    if !status_out.ok {
        return Ok(None);
    }
    let parsed_spec = resolve_single_file_pathspec(
        repo_root,
        data_dir,
        status_out.stdout,
        vec![repo_rel.to_owned()],
    )
    .await?;
    let spec = if matches!(parsed_spec, SingleFilePathspec::Untouched) && status_out.truncated {
        ensure_truncated_fallback_safe(repo_root, data_dir, &[repo_rel.to_owned()]).await?;
        SingleFilePathspec::Single(repo_rel.to_owned())
    } else {
        parsed_spec
    };
    let mut args = vec![
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
    ];
    if !push_single_file_args(&mut args, &spec, &[b, head]) {
        return Ok(None);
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
    let Some((diff, truncated)) =
        load_commit_single_file_diff(repo_root, data_dir, &sha, vec![repo_rel.to_owned()]).await?
    else {
        return Ok(None);
    };
    Ok(Some((
        diff,
        truncated,
        GitDiffCommitRef {
            sha,
            short_sha,
            message,
            base_short_sha: None,
            commit_count: 1,
        },
    )))
}
