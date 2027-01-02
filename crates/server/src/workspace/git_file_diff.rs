//! 工作区与历史提交单文件/全仓多模式 Diff 查询（支持未暂存、已暂存、相对 HEAD、回合提交区间与最近提交回退）。

use std::path::{Path, PathBuf};

use mesh_protocol::{FileLines, GitDiffCommitRef, GitDiffScope, GitDiffSource};

use crate::workspace::files::{ensure_safe_rel_path, to_slash_path};
use crate::workspace::git::{
    GitOut, MAX_SINGLE_FILE_FULL_DIFF_BYTES, read_blob_lines, read_head_sha,
    repo_relative_prefix_async, resolve_repo_root, run_git, run_git_stdout,
    run_single_file_full_diff,
};
use crate::workspace::git_diff_filter::{
    SingleFilePathspec, parse_porcelain_z, resolve_single_file_pathspec, with_repo_paths,
};
use crate::workspace::git_graph::{
    check_diff_path, ensure_truncated_fallback_safe, filtered_diff, push_single_file_args,
    validate_sha,
};
use crate::workspace::traits::{GitDiffQuery, GitDiffResult, WorkspaceError};

/// Git 空树对象 SHA-1 / SHA-256：在无首次提交（unborn `HEAD`）仓库中对比工作区与索引改动。
const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

pub(super) async fn empty_tree_hash(repo_root: &Path) -> &'static str {
    if let Ok(out) = run_git(repo_root, &["rev-parse", "--show-object-format"]).await
        && out.ok
        && out.stdout.trim() == "sha256"
    {
        return EMPTY_TREE_SHA256;
    }
    EMPTY_TREE_SHA1
}

#[derive(Clone, Copy)]
enum WorktreeMode {
    Unstaged,
    Staged,
    Head,
}

/// 将调用方传入的路径精确换算为 Git 仓库根相对路径（绝不靠磁盘 `exists()` 猜测，兼容已删除与子目录同名文件）。
async fn resolve_git_rel_path(
    repo_root: &Path,
    dir: &Path,
    rel: &str,
    path_in_repo: bool,
) -> String {
    if path_in_repo {
        return rel.to_owned();
    }
    match repo_relative_prefix_async(repo_root, dir)
        .await
        .map(|(_, prefix)| prefix)
        .filter(|s| !s.is_empty())
    {
        Some(prefix) => format!("{prefix}/{rel}"),
        None => rel.to_owned(),
    }
}

/// 沿目标路径向上查找工作区内最近已存在的父目录，精确解析子模块/多仓子仓库归属根与仓库相对路径（兼容已删除文件）。
async fn resolve_repo_from_target_parent(
    base_root: &Path,
    rel: &str,
) -> Result<Option<(PathBuf, String)>, WorkspaceError> {
    let canon_base = tokio::fs::canonicalize(base_root)
        .await
        .unwrap_or_else(|_| base_root.to_path_buf());
    let target_abs = canon_base.join(rel);
    let mut tail_parts: Vec<&std::ffi::OsStr> = Vec::new();
    if let Some(name) = target_abs.file_name() {
        tail_parts.push(name);
    }
    let mut probe = target_abs.parent();
    let ancestor = loop {
        let Some(cur) = probe else { break None };
        if !cur.starts_with(&canon_base) {
            break None;
        }
        if tokio::fs::metadata(cur).await.is_ok_and(|m| m.is_dir()) {
            let canon_cur = tokio::fs::canonicalize(cur)
                .await
                .unwrap_or_else(|_| cur.to_path_buf());
            if canon_cur.starts_with(&canon_base) {
                break Some(canon_cur);
            }
            break None;
        }
        if let Some(seg) = cur.file_name() {
            tail_parts.push(seg);
        }
        probe = cur.parent();
    };
    let Some(canon_ancestor) = ancestor else {
        return Ok(None);
    };
    let Some(found_repo) = resolve_repo_root(&canon_ancestor).await? else {
        return Ok(None);
    };
    let Some((canon_repo, sub_rel)) =
        repo_relative_prefix_async(&found_repo, &canon_ancestor).await
    else {
        return Ok(None);
    };
    let full_rel = tail_parts
        .iter()
        .rev()
        .fold(PathBuf::from(sub_rel), |acc, seg| acc.join(seg));
    let Some(slash_rel) = to_slash_path(&full_rel).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    Ok(Some((canon_repo, slash_rel)))
}

async fn resolve_diff_repo_and_path(
    dir: &Path,
    clean_path: Option<&str>,
    path_in_repo: bool,
) -> Result<(Option<PathBuf>, Option<String>), WorkspaceError> {
    let Some(p) = clean_path else {
        return Ok((resolve_repo_root(dir).await?, None));
    };
    if !path_in_repo && let Some((repo, rel)) = resolve_repo_from_target_parent(dir, p).await? {
        return Ok((Some(repo), Some(rel)));
    }
    let top_repo = resolve_repo_root(dir).await?;
    if path_in_repo
        && let Some(top_root) = top_repo.as_deref()
        && let Some((repo, rel)) = resolve_repo_from_target_parent(top_root, p).await?
    {
        return Ok((Some(repo), Some(rel)));
    }
    let resolved = match top_repo.as_deref() {
        Some(root) => resolve_git_rel_path(root, dir, p, path_in_repo).await,
        None => p.to_owned(),
    };
    Ok((top_repo, Some(resolved)))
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

#[path = "git_untracked.rs"]
mod untracked;
#[cfg(test)]
use untracked::format_untracked_synthetic_diff;
pub(super) use untracked::{
    UNTRACKED_COUNT_BUDGET, append_untracked, build_untracked_preview, collect_untracked_paths,
    count_untracked_lines,
};

pub(super) async fn resolve_worktree_pathspec_from_status(
    repo_root: &Path,
    data_dir: &Path,
    repo_rel: &str,
    status_out: GitOut,
) -> Result<SingleFilePathspec, WorkspaceError> {
    if !status_out.ok {
        return Err(WorkspaceError::Git(status_out.message()));
    }
    let spec = resolve_single_file_pathspec(
        repo_root,
        data_dir,
        status_out.stdout,
        vec![repo_rel.to_owned()],
    )
    .await?;
    if matches!(spec, SingleFilePathspec::Untouched) && status_out.truncated {
        ensure_truncated_fallback_safe(repo_root, data_dir, &[repo_rel.to_owned()]).await?;
        return Ok(SingleFilePathspec::Single(repo_rel.to_owned()));
    }
    Ok(spec)
}

/// 核查暂存区是否存在指向 `repo_rel` 的敏感重命名来源；若 `--cached --name-status` 超限截断且仓库与 `data_dir` 重叠则 fail-closed。
pub(super) async fn verify_staged_rename_safety(
    repo_root: &Path,
    data_dir: &Path,
    repo_rel: &str,
    staged_out: GitOut,
) -> Result<(), WorkspaceError> {
    resolve_worktree_pathspec_from_status(repo_root, data_dir, repo_rel, staged_out).await?;
    Ok(())
}

async fn run_worktree_diff(
    repo_root: &Path,
    data_dir: &Path,
    repo_rel: Option<&str>,
    mode: WorktreeMode,
) -> Result<(String, bool), WorkspaceError> {
    let head_tree = if matches!(mode, WorktreeMode::Head) {
        if read_head_sha(repo_root).await.is_some() {
            "HEAD"
        } else {
            empty_tree_hash(repo_root).await
        }
    } else {
        ""
    };

    let head_slice = [head_tree];
    let mode_args: &[&str] = match mode {
        WorktreeMode::Unstaged => &[],
        WorktreeMode::Staged => &["--cached"],
        WorktreeMode::Head => &head_slice,
    };
    let mut args = vec![
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
    ];
    let pathspec: SingleFilePathspec;
    let mut tainted_targets = std::collections::HashSet::new();
    if let Some(p) = repo_rel {
        // 若文件在索引中是由敏感文件暂存改名而来（如 `git mv secrets/hub.key safe.txt`），Unstaged 与 Head 同样必须拒绝泄露。
        if matches!(mode, WorktreeMode::Unstaged | WorktreeMode::Head) {
            let staged_out = run_git(
                repo_root,
                &["diff", "-M", "--name-status", "-z", "--cached", "--"],
            )
            .await?;
            verify_staged_rename_safety(repo_root, data_dir, p, staged_out).await?;
        }
        let mut ns_args = vec!["diff", "-M", "--name-status", "-z"];
        ns_args.extend_from_slice(mode_args);
        ns_args.push("--");
        let status_out = run_git(repo_root, &ns_args).await?;
        pathspec =
            resolve_worktree_pathspec_from_status(repo_root, data_dir, p, status_out).await?;
        if !push_single_file_args(&mut args, &pathspec, mode_args) {
            if !matches!(mode, WorktreeMode::Staged) {
                return build_untracked_preview(repo_root, data_dir, p).await;
            }
            return Ok((String::new(), false));
        }
    } else {
        if matches!(mode, WorktreeMode::Unstaged | WorktreeMode::Head) {
            let staged_out = run_git(
                repo_root,
                &["diff", "-M", "--name-status", "-z", "--cached", "--"],
            )
            .await?;
            tainted_targets =
                history::collect_tainted_staged_targets(repo_root, data_dir, staged_out).await?;
        }
        args.push("-M");
        args.extend_from_slice(mode_args);
        args.push("--");
    }

    if let Some(p) = repo_rel {
        let (diff, truncated) = run_single_file_full_diff(repo_root, data_dir, &args).await?;
        if truncated || !diff.trim().is_empty() {
            return Ok((diff, truncated));
        }
        if !matches!(mode, WorktreeMode::Staged) {
            return build_untracked_preview(repo_root, data_dir, p).await;
        }
        return Ok((String::new(), false));
    }

    let out = run_git(repo_root, &args).await?;
    if !out.ok {
        return Err(WorkspaceError::Git(out.message()));
    }
    let stripped = history::strip_tainted_diff_sections(out.stdout, &tainted_targets);
    let (diff, cut) = filtered_diff(repo_root, data_dir, stripped).await?;
    if matches!(mode, WorktreeMode::Staged) || cut || out.truncated {
        return Ok((diff, cut || out.truncated));
    }
    let mut paths = collect_untracked_paths(repo_root, data_dir).await?;
    paths.retain(|path| !tainted_targets.contains(path));
    append_untracked(repo_root, data_dir, diff, false, paths).await
}

#[path = "git_file_diff_history.rs"]
mod history;
pub(super) use history::{collect_tainted_staged_targets, strip_tainted_diff_sections};
use history::{load_last_commit_diff, load_turn_commit_diff};

/// 读取差异右侧那个版本的文件内容；路径解析与敏感检查和差异查询一致。
pub(super) async fn load_version_lines(
    dir: &Path,
    data_dir: &Path,
    path: &str,
    path_in_repo: bool,
    rev: &str,
    start: u64,
) -> Result<FileLines, WorkspaceError> {
    let rev = if rev.is_empty() {
        rev
    } else {
        validate_sha(rev)?
    };
    let clean = ensure_safe_rel_path(path)?;
    let (Some(repo_root), Some(rel)) =
        resolve_diff_repo_and_path(dir, Some(clean), path_in_repo).await?
    else {
        return Err(WorkspaceError::Git("当前目录不是 Git 仓库".into()));
    };
    check_diff_path(&repo_root, data_dir, &rel).await?;
    read_blob_lines(&repo_root, &format!("{rev}:{rel}"), start).await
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
    let (repo_root, resolved_path) =
        resolve_diff_repo_and_path(dir, clean_path, query.path_in_repo).await?;
    let check_base = repo_root.as_deref().unwrap_or(dir);
    if let Some(p) = resolved_path.as_deref() {
        check_diff_path(check_base, data_dir, p).await?;
    }
    let Some(repo_root) = repo_root else {
        return Ok(GitDiffResult::default());
    };

    if query.scope == GitDiffScope::Turn {
        if let (Some(path), Some(base), Some(head)) =
            (resolved_path.as_deref(), query.base_sha, query.head_sha)
            && base != head
            && validate_sha(base).is_ok()
            && let Some((diff, truncated, commit)) =
                load_turn_commit_diff(&repo_root, data_dir, path, Some(base), head).await?
        {
            return Ok(GitDiffResult {
                diff,
                truncated,
                source: GitDiffSource::TurnCommit,
                commit: Some(commit),
                ..Default::default()
            });
        }
        return Ok(GitDiffResult::default());
    }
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
            )
            .await?;
            let source = if diff.trim().is_empty() && !has_unstaged && !has_staged {
                GitDiffSource::Empty
            } else {
                GitDiffSource::Head
            };
            Ok(make(diff, truncated, source, None))
        }
        GitDiffScope::Turn => Ok(GitDiffResult::default()),
        GitDiffScope::Auto => {
            let Some(p) = resolved_path.as_deref() else {
                let (diff, truncated) =
                    run_worktree_diff(&repo_root, data_dir, None, WorktreeMode::Head).await?;
                let source = if diff.trim().is_empty() {
                    GitDiffSource::Empty
                } else {
                    GitDiffSource::Head
                };
                return Ok(make(diff, truncated, source, None));
            };
            if has_unstaged && has_staged {
                let (diff, truncated) =
                    run_worktree_diff(&repo_root, data_dir, Some(p), WorktreeMode::Head).await?;
                return Ok(make(diff, truncated, GitDiffSource::Head, None));
            }
            if has_unstaged {
                let (diff, truncated) =
                    run_worktree_diff(&repo_root, data_dir, Some(p), WorktreeMode::Unstaged)
                        .await?;
                return Ok(make(diff, truncated, GitDiffSource::Unstaged, None));
            }
            if has_staged {
                let (diff, truncated) =
                    run_worktree_diff(&repo_root, data_dir, Some(p), WorktreeMode::Staged).await?;
                return Ok(make(diff, truncated, GitDiffSource::Staged, None));
            }
            if let Some(head_sha) = query.head_sha.filter(|s| !s.trim().is_empty())
                && let Some((diff, truncated, commit)) =
                    load_turn_commit_diff(&repo_root, data_dir, p, query.base_sha, head_sha).await?
            {
                return Ok(make(
                    diff,
                    truncated,
                    GitDiffSource::TurnCommit,
                    Some(commit),
                ));
            }
            if let Some((diff, truncated, commit)) =
                load_last_commit_diff(&repo_root, data_dir, p).await?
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
