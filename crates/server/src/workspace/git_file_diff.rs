//! 工作区与历史提交单文件/全仓多模式 Diff 查询（支持未暂存、已暂存、相对 HEAD、回合提交区间与最近提交回退）。

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};

use mesh_protocol::{GitDiffCommitRef, GitDiffScope, GitDiffSource};

use crate::workspace::files::{ensure_safe_rel_path, to_slash_path};
use crate::workspace::git::{read_head_sha, resolve_repo_root, run_git, run_git_stdout};
use crate::workspace::git_diff_filter::{
    SingleFilePathspec, parse_porcelain_z, resolve_single_file_pathspec, with_repo_paths,
};
use crate::workspace::git_graph::{MAX_DIFF_BYTES, check_diff_path, filtered_diff, truncate_diff};
use crate::workspace::traits::{GitDiffQuery, GitDiffResult, WorkspaceError};

/// Git 空树对象 SHA-1：在无首次提交（unborn `HEAD`）仓库中对比工作区与索引改动。
const EMPTY_TREE_HASH: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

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

/// 沿目标路径向上查找工作区内最近已存在的父目录，精确解析子模块/多仓子仓库归属根与仓库相对路径（兼容已删除文件）。
async fn resolve_repo_from_target_parent(
    base_root: &Path,
    rel: &str,
) -> Result<Option<(PathBuf, String)>, WorkspaceError> {
    let canon_base = tokio::fs::canonicalize(base_root)
        .await
        .unwrap_or_else(|_| base_root.to_path_buf());
    let target_abs = canon_base.join(rel);
    let mut tail_parts: Vec<&OsStr> = Vec::new();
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
    let canon_repo = tokio::fs::canonicalize(&found_repo)
        .await
        .unwrap_or(found_repo);
    let Ok(sub) = canon_ancestor.strip_prefix(&canon_repo) else {
        return Ok(None);
    };
    let full_rel = tail_parts
        .iter()
        .rev()
        .fold(sub.to_path_buf(), |acc, seg| acc.join(seg));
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
        Some(root) => resolve_git_rel_path(root, dir, p, path_in_repo),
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
) -> Result<(String, bool), WorkspaceError> {
    let head_tree = if matches!(mode, WorktreeMode::Head) {
        if read_head_sha(repo_root).await.is_some() {
            "HEAD"
        } else {
            EMPTY_TREE_HASH
        }
    } else {
        ""
    };

    let mut args = vec![
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
    ];
    let pathspec: SingleFilePathspec;
    if let Some(p) = repo_rel {
        // 若文件在索引中是由敏感文件暂存改名而来（如 `git mv .env safe.txt`），未暂存查询同样必须拒绝泄露上下文。
        if matches!(mode, WorktreeMode::Unstaged) {
            let staged_z = run_git_stdout(
                repo_root,
                &["diff", "-M", "--name-status", "-z", "--cached"],
            )
            .await?;
            let _ = resolve_single_file_pathspec(repo_root, data_dir, staged_z, vec![p.to_owned()])
                .await?;
        }
        let mut ns_args = vec!["diff", "-M", "--name-status", "-z"];
        match mode {
            WorktreeMode::Unstaged => {}
            WorktreeMode::Staged => ns_args.push("--cached"),
            WorktreeMode::Head => ns_args.push(head_tree),
        }
        let status_z = run_git_stdout(repo_root, &ns_args).await?;
        pathspec =
            resolve_single_file_pathspec(repo_root, data_dir, status_z, vec![p.to_owned()]).await?;
        if matches!(pathspec, SingleFilePathspec::Untouched) {
            if !matches!(mode, WorktreeMode::Staged) {
                return build_untracked_preview(repo_root, data_dir, p).await;
            }
            return Ok((String::new(), false));
        }
        if matches!(pathspec, SingleFilePathspec::Renamed { .. }) {
            args.push("-M");
        }
        match mode {
            WorktreeMode::Unstaged => {}
            WorktreeMode::Staged => args.push("--cached"),
            WorktreeMode::Head => args.push(head_tree),
        }
        args.push("--");
        match &pathspec {
            SingleFilePathspec::Single(target) => args.push(target.as_str()),
            SingleFilePathspec::Renamed { old_path, new_path } => {
                args.push(old_path.as_str());
                args.push(new_path.as_str());
            }
            SingleFilePathspec::Untouched => {}
        }
    } else {
        args.push("-M");
        match mode {
            WorktreeMode::Unstaged => {}
            WorktreeMode::Staged => args.push("--cached"),
            WorktreeMode::Head => args.push(head_tree),
        }
    }

    let out = run_git(repo_root, &args).await?;
    if !out.ok {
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

#[path = "git_file_diff_history.rs"]
mod history;
use history::{load_last_commit_diff, load_turn_commit_diff};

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
