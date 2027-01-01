//! 工作区与历史提交单文件/全仓多模式 Diff 查询（支持未暂存、已暂存、相对 HEAD、回合提交区间与最近提交回退）。

use std::io::Read;
use std::path::{Path, PathBuf};

use mesh_protocol::{GitDiffCommitRef, GitDiffScope, GitDiffSource};

use crate::workspace::file_content::is_probably_binary;
use crate::workspace::files::{ensure_safe_rel_path, to_slash_path};
use crate::workspace::git::{
    GitOut, MAX_SINGLE_FILE_FULL_DIFF_BYTES, read_head_sha, repo_relative_prefix_async,
    resolve_repo_root, run_git, run_git_stdout, run_single_file_full_diff,
};
use crate::workspace::git_diff_filter::{
    SingleFilePathspec, parse_porcelain_z, resolve_single_file_pathspec, with_repo_paths,
};
use crate::workspace::git_graph::{
    check_diff_path, ensure_truncated_fallback_safe, filtered_diff, push_single_file_args,
};
use crate::workspace::traits::{GitDiffQuery, GitDiffResult, WorkspaceError};

/// Git 空树对象 SHA-1 / SHA-256：在无首次提交（unborn `HEAD`）仓库中对比工作区与索引改动。
const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

async fn empty_tree_hash(repo_root: &Path) -> &'static str {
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

/// 按 `max_bytes` 预算构建未跟踪文本文件的合成 Diff：先按预算写入正文并统计实际行数，
/// 再拼装 `@@ -0,0 +1,<written_lines> @@` hunk 头，确保声明行数与实际正文严格一致。
fn format_untracked_synthetic_diff(repo_rel: &str, text: &str, max_bytes: usize) -> (String, bool) {
    let header_path = history::format_diff_b_path(repo_rel);
    let prefix = format!("--- /dev/null\n+++ {header_path}\n");
    let total_lines = text.lines().count();
    let max_hunk_len = format!("@@ -0,0 +1,{total_lines} @@\n").len();
    let body_budget = max_bytes.saturating_sub(prefix.len().saturating_add(max_hunk_len));
    let mut body = String::new();
    let mut written_lines = 0usize;
    let mut capped = false;
    for line in text.lines() {
        let needed = line.len().saturating_add(2);
        if body.len().saturating_add(needed) <= body_budget {
            body.push('+');
            body.push_str(line);
            body.push('\n');
            written_lines += 1;
        } else {
            capped = true;
            if written_lines == 0 && body_budget >= 2 {
                let (cut, _) = crate::util::truncate_utf8_prefix(line, body_budget - 2);
                body.push('+');
                body.push_str(cut);
                body.push('\n');
                written_lines = 1;
            }
            break;
        }
    }
    let out = format!("{prefix}@@ -0,0 +1,{written_lines} @@\n{body}");
    (out, capped)
}

pub(super) async fn build_untracked_preview(
    repo_root: &Path,
    data_dir: &Path,
    repo_rel: &str,
) -> Result<(String, bool), WorkspaceError> {
    build_untracked_preview_budget(
        repo_root,
        data_dir,
        repo_rel,
        MAX_SINGLE_FILE_FULL_DIFF_BYTES,
    )
    .await
}

/// 对已经由 `status --porcelain=v1` 确认的未跟踪文件直接构造合成 Diff（免去 200+ 次重复 `git ls-files` 子进程）。
pub(super) async fn build_confirmed_untracked_preview_budget(
    repo_root: &Path,
    data_dir: &Path,
    repo_rel: &str,
    max_bytes: usize,
) -> Result<(String, bool), WorkspaceError> {
    if max_bytes == 0 {
        return Ok((String::new(), true));
    }
    let p = repo_rel.to_owned();
    with_repo_paths(repo_root, data_dir, move |paths| {
        let Some(file) = paths.worktree_file(&p) else {
            return (String::new(), false);
        };
        let mut bytes = Vec::new();
        if file
            .take((max_bytes + 1) as u64)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.contains(&0)
            || is_probably_binary(&bytes)
        {
            return (String::new(), false);
        }
        let text = String::from_utf8_lossy(&bytes);
        format_untracked_synthetic_diff(&p, &text, max_bytes)
    })
    .await
}

pub(super) async fn build_untracked_preview_budget(
    repo_root: &Path,
    data_dir: &Path,
    repo_rel: &str,
    max_bytes: usize,
) -> Result<(String, bool), WorkspaceError> {
    if max_bytes == 0 {
        return Ok((String::new(), true));
    }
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
    build_confirmed_untracked_preview_budget(repo_root, data_dir, repo_rel, max_bytes).await
}

/// 解析工作区 `--name-status -z` 结果；大仓库超限截断且未命中前缀时：
/// 仓库与 `data_dir` 重叠则 fail-closed 拒绝，否则复核敏感路径后回退无 `-M` 单路径 diff。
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
    if out.truncated || !out.stdout.trim().is_empty() {
        let stripped = history::strip_tainted_diff_sections(out.stdout, &tainted_targets);
        let (diff, truncated) = filtered_diff(repo_root, data_dir, stripped).await?;
        return Ok((diff, out.truncated || truncated));
    }
    Ok((String::new(), false))
}

#[path = "git_file_diff_history.rs"]
mod history;
pub(super) use history::{collect_tainted_staged_targets, strip_tainted_diff_sections};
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
