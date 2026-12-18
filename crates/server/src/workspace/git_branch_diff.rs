//! 分支总改动 Diff（`merge-base...HEAD`）与脏目录聚合：供「Git」标签页一键审阅当前分支相对基线分支的净改动。

use std::collections::BTreeSet;
use std::path::Path;

use mesh_protocol::{GitBranchDiff, GitStatusFile};

use super::files::ensure_safe_rel_path;
use super::git::{resolve_repo_root, run_git_bounded, run_git_stdout as run_git};
use super::git_diff_filter::{filter_sensitive_diff, with_repo_paths};
use super::git_graph::{check_diff_path, parse_commit_files, truncate_diff, validate_ref_name};
use super::traits::WorkspaceError;

/// 从脏文件清单提取全部祖先目录集合（升序去重，供前端文件树「仅看改动」免 BFS 一次性展开）。
pub(super) fn collect_dirty_dirs(dirty_files: &[GitStatusFile]) -> Vec<String> {
    let mut dirs = BTreeSet::new();
    for file in dirty_files {
        let mut cur = file.path.as_str();
        while let Some((parent, _)) = cur.rsplit_once('/') {
            if parent.is_empty() {
                break;
            }
            if !dirs.insert(parent.to_owned()) {
                break;
            }
            cur = parent;
        }
    }
    dirs.into_iter().collect()
}

/// 当会话根目录位于仓库子目录时，将仓库相对的脏路径映射为会话根目录相对路径后聚合祖先目录。
pub(super) fn collect_session_dirty_dirs(
    canon_repo: &Path,
    dir: &Path,
    dirty_files: &[GitStatusFile],
) -> Vec<String> {
    let canon_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let prefix = canon_dir
        .strip_prefix(canon_repo)
        .ok()
        .and_then(super::files::to_slash_path)
        .unwrap_or_default();
    if prefix.is_empty() {
        return collect_dirty_dirs(dirty_files);
    }
    let prefix_slash = format!("{prefix}/");
    let mut dirs = BTreeSet::new();
    for file in dirty_files {
        let Some(rel) = file.path.strip_prefix(&prefix_slash) else {
            continue;
        };
        let mut cur = rel;
        while let Some((parent, _)) = cur.rsplit_once('/') {
            if parent.is_empty() {
                break;
            }
            if !dirs.insert(parent.to_owned()) {
                break;
            }
            cur = parent;
        }
    }
    dirs.into_iter().collect()
}

/// 自动探测当前仓库的默认基线分支（优先 `origin/HEAD` 符号引用，再回退 `main`/`master`/`develop`/`trunk`）。
async fn detect_base_ref(repo_root: &Path, current_branch: Option<&str>) -> Option<String> {
    if let Ok(sym) = run_git(
        repo_root,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .await
    {
        let trimmed = sym.trim();
        if !trimmed.is_empty() && Some(trimmed) != current_branch {
            return Some(trimmed.to_owned());
        }
    }
    for cand in [
        "main",
        "master",
        "origin/main",
        "origin/master",
        "develop",
        "trunk",
    ] {
        if current_branch == Some(cand) {
            continue;
        }
        let check = run_git(repo_root, &["rev-parse", "--verify", "--quiet", cand]).await;
        if check.is_ok_and(|out| !out.trim().is_empty()) {
            return Some(cand.to_owned());
        }
    }
    None
}

async fn read_current_branch(repo_root: &Path) -> Option<String> {
    let out = run_git(repo_root, &["symbolic-ref", "--short", "-q", "HEAD"])
        .await
        .ok()?;
    let name = out.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// 读取当前分支相对默认或指定基线分支（`merge-base...HEAD`）的总改动文件清单与有界 diff。
/// 在游离 HEAD、无提交、无上游基线分支或与基线无差异时优雅降级返回空清单与中文提示。
pub(super) async fn load_git_branch_diff(
    dir: &Path,
    data_dir: &Path,
    base_ref: Option<&str>,
    path: Option<&str>,
    ignore_whitespace: bool,
) -> Result<GitBranchDiff, WorkspaceError> {
    let clean_path = path
        .filter(|s| !s.is_empty())
        .map(ensure_safe_rel_path)
        .transpose()?;
    let Some(repo_root) = resolve_repo_root(dir).await? else {
        return Ok(GitBranchDiff {
            current_branch: None,
            base_ref: None,
            files: Vec::new(),
            diff: String::new(),
            truncated: false,
            note: Some("当前目录不是 Git 仓库".into()),
        });
    };
    if let Some(p) = clean_path {
        check_diff_path(&repo_root, data_dir, p).await?;
    }

    let current_branch = read_current_branch(&repo_root).await;
    let resolved_base = match base_ref.map(str::trim).filter(|s| !s.is_empty()) {
        Some(explicit) => Some(validate_ref_name(explicit)?.to_owned()),
        None => detect_base_ref(&repo_root, current_branch.as_deref()).await,
    };

    if current_branch.is_none() && resolved_base.is_none() {
        return Ok(GitBranchDiff {
            current_branch: None,
            base_ref: None,
            files: Vec::new(),
            diff: String::new(),
            truncated: false,
            note: Some("当前处于游离 HEAD 且未找到默认基线分支".into()),
        });
    }
    let Some(base) = resolved_base else {
        return Ok(GitBranchDiff {
            current_branch,
            base_ref: None,
            files: Vec::new(),
            diff: String::new(),
            truncated: false,
            note: Some("未找到可对比的基线分支（如 main / master）".into()),
        });
    };

    // 确认基线分支与 HEAD 存在共同祖先。
    let merge_base = match run_git(&repo_root, &["merge-base", &base, "HEAD"]).await {
        Ok(out) => out.trim().to_owned(),
        Err(_) => {
            return Ok(GitBranchDiff {
                current_branch,
                base_ref: Some(base.clone()),
                files: Vec::new(),
                diff: String::new(),
                truncated: false,
                note: Some(format!("无法计算与基线分支 {base} 的共同祖先")),
            });
        }
    };
    let head_sha = run_git(&repo_root, &["rev-parse", "HEAD"])
        .await
        .ok()
        .map(|s| s.trim().to_owned());
    if head_sha.as_deref() == Some(merge_base.as_str())
        && current_branch.as_deref() == Some(base.as_str())
    {
        return Ok(GitBranchDiff {
            current_branch,
            base_ref: Some(base.clone()),
            files: Vec::new(),
            diff: String::new(),
            truncated: false,
            note: Some(format!("当前位于基线分支 {base}，暂无分支总改动")),
        });
    }
    if head_sha.as_deref() == Some(merge_base.as_str()) {
        return Ok(GitBranchDiff {
            current_branch,
            base_ref: Some(base.clone()),
            files: Vec::new(),
            diff: String::new(),
            truncated: false,
            note: Some(format!("当前分支相对 {base} 暂无新提交")),
        });
    }

    let mut diff_args = vec![
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
    ];
    if ignore_whitespace {
        diff_args.push("-w");
    }
    diff_args.push(&merge_base);
    diff_args.push("HEAD");
    if let Some(p) = clean_path {
        diff_args.push("--");
        diff_args.push(p);
    }

    if clean_path.is_some() {
        let (raw_diff, capped) = run_git_bounded(&repo_root, &diff_args).await?;
        let (diff, truncated) = with_repo_paths(&repo_root, data_dir, move |paths| {
            truncate_diff(filter_sensitive_diff(paths, raw_diff))
        })
        .await?;
        return Ok(GitBranchDiff {
            current_branch,
            base_ref: Some(base),
            files: Vec::new(),
            diff,
            truncated: capped || truncated,
            note: None,
        });
    }

    let status_args = ["diff", "--name-status", "-z", &merge_base, "HEAD"];
    let numstat_args = ["diff", "--numstat", "-z", &merge_base, "HEAD"];
    let (status_res, numstat_res, diff_res) = tokio::join!(
        run_git_bounded(&repo_root, &status_args),
        run_git_bounded(&repo_root, &numstat_args),
        run_git_bounded(&repo_root, &diff_args),
    );
    let (status_out, status_capped) = status_res?;
    let (numstat_out, numstat_capped) = numstat_res?;
    let (raw_diff, diff_capped) = diff_res?;

    let (files, (diff, truncated)) = with_repo_paths(&repo_root, data_dir, move |paths| {
        (
            parse_commit_files(paths, &status_out, &numstat_out),
            truncate_diff(filter_sensitive_diff(paths, raw_diff)),
        )
    })
    .await?;
    let empty_note = (files.is_empty() && diff.trim().is_empty())
        .then(|| format!("当前分支相对 {base} 无净改动"));

    Ok(GitBranchDiff {
        current_branch,
        base_ref: Some(base),
        files,
        diff,
        truncated: truncated || diff_capped || status_capped || numstat_capped,
        note: empty_note,
    })
}

#[cfg(test)]
#[path = "git_branch_diff_tests.rs"]
mod tests;
