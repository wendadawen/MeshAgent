//! 工作区与历史提交单文件/全仓多模式 Diff 查询（支持未暂存、已暂存、相对 HEAD、回合提交区间与最近提交回退）。

use std::io::Read;
use std::path::Path;

use mesh_protocol::{GitDiffCommitRef, GitDiffScope, GitDiffSource};

use crate::workspace::files::{ensure_safe_rel_path, to_slash_path};
use crate::workspace::git::{resolve_repo_root, run_git, run_git_bounded, run_git_stdout};
use crate::workspace::git_diff_filter::{parse_porcelain_z, with_repo_paths};
use crate::workspace::git_graph::{
    MAX_DIFF_BYTES, check_diff_path, filtered_diff, truncate_diff, validate_sha,
};
use crate::workspace::traits::{GitDiffQuery, GitDiffResult, WorkspaceError};

#[derive(Clone, Copy)]
enum WorktreeMode {
    Unstaged,
    Staged,
    Head,
}

/// 将调用方传入的路径精确换算为 Git 仓库根相对路径（绝不靠磁盘 `exists()` 猜测，兼容已删除与子目录同名文件）。
fn resolve_git_rel_path(repo_root: &Path, dir: &Path, rel: &str, path_in_repo: bool) -> String {
    if path_in_repo {
        return rel.to_owned();
    }
    let canon_root = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let canon_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let Ok(sub) = canon_dir.strip_prefix(&canon_root) else {
        return rel.to_owned();
    };
    let Some(prefix) = to_slash_path(sub).filter(|s| !s.is_empty()) else {
        return rel.to_owned();
    };
    format!("{prefix}/{rel}")
}

async fn probe_file_dirty_flags(
    repo_root: &Path,
    data_dir: &Path,
    repo_rel: &str,
) -> Result<(bool, bool), WorkspaceError> {
    let out = run_git(
        repo_root,
        &[
            "--literal-pathspecs",
            "status",
            "--porcelain",
            "-z",
            "-uall",
            "--",
            repo_rel,
        ],
    )
    .await?;
    if !out.ok || out.truncated {
        return Ok((false, false));
    }
    let status_out = out.stdout;
    with_repo_paths(repo_root, data_dir, move |paths| {
        let mut has_unstaged = false;
        let mut has_staged = false;
        for rec in parse_porcelain_z(&status_out, paths) {
            if rec.x == '?' && rec.y == '?' {
                has_unstaged = true;
                continue;
            }
            if rec.x != ' ' {
                has_staged = true;
            }
            if rec.y != ' ' {
                has_unstaged = true;
            }
        }
        (has_unstaged, has_staged)
    })
    .await
}

async fn build_untracked_preview(
    repo_root: &Path,
    data_dir: &Path,
    repo_rel: &str,
) -> Result<(String, bool), WorkspaceError> {
    let mut untracked = run_git_stdout(
        repo_root,
        &[
            "--literal-pathspecs",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            repo_rel,
        ],
    )
    .await?;
    if untracked.strip_suffix('\0') != Some(repo_rel) {
        untracked = run_git_stdout(
            repo_root,
            &[
                "--literal-pathspecs",
                "ls-files",
                "--others",
                "-z",
                "--",
                repo_rel,
            ],
        )
        .await?;
    }
    if untracked.strip_suffix('\0') != Some(repo_rel) {
        return Ok((String::new(), false));
    }
    let p = repo_rel.to_owned();
    with_repo_paths(repo_root, data_dir, move |paths| {
        let Some(file) = paths.worktree_file(&p) else {
            return (String::new(), false);
        };
        let mut bytes = Vec::new();
        if file
            .take((MAX_DIFF_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes[..bytes.len().min(4096)].contains(&0)
        {
            return (String::new(), false);
        }
        let text = String::from_utf8_lossy(&bytes);
        let mut synthetic = format!(
            "--- /dev/null\n+++ b/{p}\n@@ -0,0 +1,{} @@\n",
            text.lines().count()
        );
        for line in text.lines() {
            synthetic.push('+');
            synthetic.push_str(line);
            synthetic.push('\n');
            if synthetic.len() > MAX_DIFF_BYTES {
                break;
            }
        }
        truncate_diff(synthetic)
    })
    .await
}

async fn run_worktree_diff(
    repo_root: &Path,
    data_dir: &Path,
    repo_rel: Option<&str>,
    mode: WorktreeMode,
    ignore_whitespace: bool,
) -> Result<(String, bool), WorkspaceError> {
    let mut args = vec![
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
    ];
    match mode {
        WorktreeMode::Unstaged => {}
        WorktreeMode::Staged => args.push("--cached"),
        WorktreeMode::Head => args.push("HEAD"),
    }
    if ignore_whitespace {
        args.push("-w");
    }
    if let Some(p) = repo_rel {
        args.push("--");
        args.push(p);
    }
    let out = run_git(repo_root, &args).await?;
    // 无首次提交的仓库执行 `git diff HEAD` 会失败，平滑降级为 `--cached` 并按需补全未跟踪预览。
    if !out.ok {
        if matches!(mode, WorktreeMode::Head) {
            return Box::pin(run_worktree_diff(
                repo_root,
                data_dir,
                repo_rel,
                WorktreeMode::Staged,
                ignore_whitespace,
            ))
            .await;
        }
        return Err(WorkspaceError::Git(if out.stderr.trim().is_empty() {
            out.stdout.trim().to_owned()
        } else {
            out.stderr.trim().to_owned()
        }));
    }
    if out.truncated || !out.stdout.trim().is_empty() {
        let (diff, truncated) = filtered_diff(repo_root, data_dir, out.stdout).await?;
        return Ok((diff, out.truncated || truncated));
    }
    if !matches!(mode, WorktreeMode::Staged)
        && let Some(p) = repo_rel
    {
        return build_untracked_preview(repo_root, data_dir, p).await;
    }
    Ok((String::new(), false))
}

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

async fn load_turn_commit_diff(
    repo_root: &Path,
    data_dir: &Path,
    repo_rel: &str,
    base_sha: Option<&str>,
    head_sha: &str,
    ignore_whitespace: bool,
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
    let mut args = vec!["--literal-pathspecs"];
    if let Some(b) = base {
        args.extend(["diff", "--no-ext-diff", "--no-textconv"]);
        if ignore_whitespace {
            args.push("-w");
        }
        args.extend([b, head, "--", repo_rel]);
    } else {
        args.extend([
            "show",
            "--format=",
            "--patch",
            "--no-ext-diff",
            "--no-textconv",
        ]);
        if ignore_whitespace {
            args.push("-w");
        }
        args.extend([head, "--", repo_rel]);
    }
    let out = run_git(repo_root, &args).await?;
    if !out.ok {
        return Ok(None);
    }
    let (diff, truncated) = filtered_diff(repo_root, data_dir, out.stdout).await?;
    if !diff.trim().is_empty() || out.truncated {
        return Ok(Some((diff, out.truncated || truncated, meta)));
    }
    // 开启 `-w` 时确认该提交区间确实改过此文件，避免被误踢回更早提交。
    if ignore_whitespace {
        let mut check = vec!["--literal-pathspecs"];
        if let Some(b) = base {
            check.extend(["diff", "--name-only", b, head, "--", repo_rel]);
        } else {
            check.extend(["show", "--format=", "--name-only", head, "--", repo_rel]);
        }
        if let Ok(res) = run_git(repo_root, &check).await
            && res.ok
            && !res.stdout.trim().is_empty()
        {
            return Ok(Some((String::new(), false, meta)));
        }
    }
    Ok(None)
}

async fn load_last_commit_diff(
    repo_root: &Path,
    data_dir: &Path,
    repo_rel: &str,
    ignore_whitespace: bool,
) -> Result<Option<(String, bool, GitDiffCommitRef)>, WorkspaceError> {
    let log_out = run_git(
        repo_root,
        &[
            "--literal-pathspecs",
            "log",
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
    let mut args = vec![
        "--literal-pathspecs",
        "show",
        "--format=",
        "--patch",
        "--no-ext-diff",
        "--no-textconv",
    ];
    if ignore_whitespace {
        args.push("-w");
    }
    args.extend([sha.as_str(), "--", repo_rel]);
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

/// 统一读取工作区或提交区间的有界 diff，严格拦截敏感凭据并返回差异来源与暂存/未暂存双侧标记。
pub(super) async fn load_git_diff(
    dir: &Path,
    data_dir: &Path,
    query: GitDiffQuery<'_>,
) -> Result<GitDiffResult, WorkspaceError> {
    let clean_path = query
        .path
        .filter(|s| !s.is_empty())
        .map(ensure_safe_rel_path)
        .transpose()?;
    let repo_root = resolve_repo_root(dir).await?;
    let resolved_path: Option<String> = match (clean_path, repo_root.as_deref()) {
        (Some(p), Some(root)) => Some(resolve_git_rel_path(root, dir, p, query.path_in_repo)),
        (Some(p), None) => Some(p.to_owned()),
        (None, _) => None,
    };
    let check_base = repo_root.as_deref().unwrap_or(dir);
    if let Some(p) = resolved_path.as_deref() {
        check_diff_path(check_base, data_dir, p).await?;
    }
    let Some(repo_root) = repo_root else {
        return Ok(GitDiffResult::default());
    };

    let (has_unstaged, has_staged) = match resolved_path.as_deref() {
        Some(p) => probe_file_dirty_flags(&repo_root, data_dir, p).await?,
        None => (false, false),
    };

    let make = |diff: String,
                truncated: bool,
                source: GitDiffSource,
                commit: Option<GitDiffCommitRef>| GitDiffResult {
        diff,
        truncated,
        source,
        has_unstaged,
        has_staged,
        commit,
    };

    match query.scope {
        GitDiffScope::Unstaged => {
            let (diff, truncated) = run_worktree_diff(
                &repo_root,
                data_dir,
                resolved_path.as_deref(),
                WorktreeMode::Unstaged,
                query.ignore_whitespace,
            )
            .await?;
            let source = if diff.trim().is_empty() && !has_unstaged {
                GitDiffSource::Empty
            } else {
                GitDiffSource::Unstaged
            };
            Ok(make(diff, truncated, source, None))
        }
        GitDiffScope::Staged => {
            let (diff, truncated) = run_worktree_diff(
                &repo_root,
                data_dir,
                resolved_path.as_deref(),
                WorktreeMode::Staged,
                query.ignore_whitespace,
            )
            .await?;
            let source = if diff.trim().is_empty() && !has_staged {
                GitDiffSource::Empty
            } else {
                GitDiffSource::Staged
            };
            Ok(make(diff, truncated, source, None))
        }
        GitDiffScope::Head => {
            let (diff, truncated) = run_worktree_diff(
                &repo_root,
                data_dir,
                resolved_path.as_deref(),
                WorktreeMode::Head,
                query.ignore_whitespace,
            )
            .await?;
            let source = if diff.trim().is_empty() && !has_unstaged && !has_staged {
                GitDiffSource::Empty
            } else {
                GitDiffSource::Head
            };
            Ok(make(diff, truncated, source, None))
        }
        GitDiffScope::Auto => {
            let Some(p) = resolved_path.as_deref() else {
                let (diff, truncated) = run_worktree_diff(
                    &repo_root,
                    data_dir,
                    None,
                    WorktreeMode::Head,
                    query.ignore_whitespace,
                )
                .await?;
                let source = if diff.trim().is_empty() {
                    GitDiffSource::Empty
                } else {
                    GitDiffSource::Head
                };
                return Ok(make(diff, truncated, source, None));
            };
            if has_unstaged && has_staged {
                let (diff, truncated) = run_worktree_diff(
                    &repo_root,
                    data_dir,
                    Some(p),
                    WorktreeMode::Head,
                    query.ignore_whitespace,
                )
                .await?;
                return Ok(make(diff, truncated, GitDiffSource::Head, None));
            }
            if has_unstaged {
                let (diff, truncated) = run_worktree_diff(
                    &repo_root,
                    data_dir,
                    Some(p),
                    WorktreeMode::Unstaged,
                    query.ignore_whitespace,
                )
                .await?;
                return Ok(make(diff, truncated, GitDiffSource::Unstaged, None));
            }
            if has_staged {
                let (diff, truncated) = run_worktree_diff(
                    &repo_root,
                    data_dir,
                    Some(p),
                    WorktreeMode::Staged,
                    query.ignore_whitespace,
                )
                .await?;
                return Ok(make(diff, truncated, GitDiffSource::Staged, None));
            }
            if let Some(head_sha) = query.head_sha.filter(|s| !s.trim().is_empty())
                && let Some((diff, truncated, commit)) = load_turn_commit_diff(
                    &repo_root,
                    data_dir,
                    p,
                    query.base_sha,
                    head_sha,
                    query.ignore_whitespace,
                )
                .await?
            {
                return Ok(make(
                    diff,
                    truncated,
                    GitDiffSource::TurnCommit,
                    Some(commit),
                ));
            }
            if let Some((diff, truncated, commit)) =
                load_last_commit_diff(&repo_root, data_dir, p, query.ignore_whitespace).await?
            {
                return Ok(make(
                    diff,
                    truncated,
                    GitDiffSource::LastCommit,
                    Some(commit),
                ));
            }
            Ok(GitDiffResult::default())
        }
    }
}

#[cfg(test)]
#[path = "git_file_diff_tests.rs"]
mod tests;
