//! 分支总改动 Diff（`merge-base` 至当前工作区）：包含已提交、暂存、未暂存与未跟踪新文件的全量净改动。

use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::path::Path;

use mesh_protocol::{GitBranchDiff, GitFileChange};

use super::file_content::is_probably_binary;
use super::files::{ensure_safe_rel_path, to_slash_path};
use super::git::{
    resolve_repo_root, run_git, run_git_bounded, run_git_stdout, run_single_file_full_diff,
};
use super::git_diff_filter::{parse_commit_files, parse_porcelain_z, with_repo_paths};
use super::git_file_diff::{
    build_confirmed_untracked_preview_budget, build_untracked_preview,
    collect_tainted_staged_targets, resolve_worktree_pathspec_from_status,
    strip_tainted_diff_sections, verify_staged_rename_safety,
};
use super::git_graph::{
    MAX_DIFF_BYTES, check_diff_path, filtered_diff, push_single_file_args, validate_ref_name,
};
use super::traits::WorkspaceError;

const MAX_CANDIDATE_BRANCHES: usize = 12;
const MAX_UNTRACKED_LINE_COUNT_BYTES: u64 = 256 * 1024;
const STANDARD_DEFAULT_NAMES: &[&str] = &[
    "main",
    "master",
    "origin/main",
    "origin/master",
    "develop",
    "trunk",
];

async fn read_current_branch(repo_root: &Path) -> Option<String> {
    let out = run_git_stdout(repo_root, &["symbolic-ref", "--short", "-q", "HEAD"])
        .await
        .ok()?;
    let name = out.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

async fn verify_commit_ref(repo_root: &Path, cand: &str) -> bool {
    if validate_ref_name(cand).is_err() {
        return false;
    }
    let target = format!("{cand}^{{commit}}");
    run_git_stdout(repo_root, &["rev-parse", "--verify", "--quiet", &target])
        .await
        .is_ok_and(|out| !out.trim().is_empty())
}

fn looks_like_raw_sha(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_reflog_created_from(reflog_subjects: &str, current_branch: &str) -> Option<String> {
    let oldest = reflog_subjects
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    let raw = oldest.strip_prefix("branch: Created from ")?.trim();
    let cleaned = raw
        .strip_prefix("refs/heads/")
        .or_else(|| raw.strip_prefix("refs/remotes/"))
        .unwrap_or(raw)
        .trim();
    if cleaned.is_empty()
        || cleaned == "HEAD"
        || cleaned == current_branch
        || cleaned.starts_with('-')
        || looks_like_raw_sha(cleaned)
    {
        return None;
    }
    Some(cleaned.to_owned())
}

async fn detect_reflog_base(repo_root: &Path, current_branch: &str) -> Option<String> {
    let full_ref = format!("refs/heads/{current_branch}");
    let out = run_git(repo_root, &["reflog", "show", "--format=%gs", &full_ref])
        .await
        .ok()?;
    if !out.ok {
        return None;
    }
    let cand = parse_reflog_created_from(&out.stdout, current_branch)?;
    verify_commit_ref(repo_root, &cand).await.then_some(cand)
}

async fn detect_origin_default(repo_root: &Path) -> (Option<String>, Option<String>) {
    let Ok(sym) = run_git_stdout(
        repo_root,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .await
    else {
        return (None, None);
    };
    let remote = sym.trim();
    if remote.is_empty() {
        return (None, None);
    }
    let local = remote
        .strip_prefix("origin/")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (local, Some(remote.to_owned()))
}

fn is_default_name(name: &str, local_default: Option<&str>, remote_default: Option<&str>) -> bool {
    local_default == Some(name)
        || remote_default == Some(name)
        || STANDARD_DEFAULT_NAMES.contains(&name)
}

/// 智能探测「切出来的分支」：
/// 1) 当前分支 reflog 的 `branch: Created from <src>` 真实切出记录；
/// 2) 若当前即默认主分支，优先对比上游追踪分支（如 `origin/main`）；
/// 3) 其余分支在最近本地/默认候选中选领先提交最少且非自身子分支的最近祖先（平局优先主分支）。
async fn detect_base_ref(repo_root: &Path, current_branch: Option<&str>) -> Option<String> {
    if let Some(cur) = current_branch
        && let Some(from_reflog) = detect_reflog_base(repo_root, cur).await
    {
        return Some(from_reflog);
    }

    let (local_default, remote_default) = detect_origin_default(repo_root).await;
    let cur_is_default = current_branch
        .is_some_and(|c| is_default_name(c, local_default.as_deref(), remote_default.as_deref()));

    if cur_is_default
        && let Ok(up) = run_git_stdout(
            repo_root,
            &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
        )
        .await
    {
        let trimmed = up.trim();
        if !trimmed.is_empty()
            && Some(trimmed) != current_branch
            && verify_commit_ref(repo_root, trimmed).await
        {
            return Some(trimmed.to_owned());
        }
    }

    // 单次 `for-each-ref` 批量拉取所有本地/远端分支及其 commit 有效性，取代数十次串行 `rev-parse`。
    let mut valid_refs: HashSet<String> = HashSet::new();
    let mut recent_refs: Vec<(String, bool)> = Vec::new();
    if let Ok(out) = run_git_stdout(
        repo_root,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname:short)\t%(refname)\t%(objecttype)",
            "refs/heads",
            "refs/remotes",
        ],
    )
    .await
    {
        for line in out.lines() {
            let mut parts = line.splitn(3, '\t');
            let (Some(short), Some(full), Some(kind)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if short.is_empty() || full.ends_with("/HEAD") || kind != "commit" {
                continue;
            }
            valid_refs.insert(short.to_owned());
            if recent_refs.len() < 24 {
                recent_refs.push((short.to_owned(), full.starts_with("refs/remotes/")));
            }
        }
    }

    let own_remote = current_branch.map(|c| format!("origin/{c}"));
    let mut seen = HashSet::new();
    let mut candidates: VecDeque<(String, bool)> = VecDeque::new();
    let mut push_cand = |name: String, is_remote: bool| {
        if current_branch == Some(name.as_str())
            || name.ends_with("/HEAD")
            || (!cur_is_default && own_remote.as_deref() == Some(name.as_str()))
            || !valid_refs.contains(&name)
            || validate_ref_name(&name).is_err()
        {
            return;
        }
        if seen.insert(name.clone()) {
            candidates.push_back((name, is_remote));
        }
    };

    if let Some(ref d) = local_default {
        push_cand(d.clone(), false);
    }
    for &name in STANDARD_DEFAULT_NAMES {
        push_cand(name.to_owned(), name.contains('/'));
    }
    if let Some(ref r) = remote_default {
        push_cand(r.clone(), true);
    }
    for (short, is_remote) in recent_refs {
        push_cand(short, is_remote);
    }

    let mut best: Option<((u32, bool, bool, u32), String)> = None;
    let mut checked = 0usize;
    while let Some((cand, is_remote)) = candidates.pop_front() {
        if checked >= MAX_CANDIDATE_BRANCHES {
            break;
        }
        checked += 1;
        let range = format!("{cand}...HEAD");
        let Ok(out) = run_git(repo_root, &["rev-list", "--left-right", "--count", &range]).await
        else {
            continue;
        };
        if !out.ok {
            continue;
        }
        let mut parts = out.stdout.split_whitespace();
        let (Some(b_str), Some(a_str)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(behind), Ok(ahead)) = (b_str.parse::<u32>(), a_str.parse::<u32>()) else {
            continue;
        };
        // 严格过滤由当前分支切出的下游子分支（HEAD 是其真祖先）。
        if ahead == 0 && behind > 0 {
            continue;
        }
        let is_default =
            is_default_name(&cand, local_default.as_deref(), remote_default.as_deref());
        let score = (ahead, !is_default, is_remote, behind);
        if best.as_ref().is_none_or(|(b, _)| score < *b) {
            best = Some((score, cand));
        }
    }
    best.map(|(_, name)| name)
}

fn empty_branch_diff(
    current_branch: Option<String>,
    base_ref: Option<String>,
    commit_count: u32,
    note: impl Into<String>,
) -> GitBranchDiff {
    GitBranchDiff {
        current_branch,
        base_ref,
        commit_count,
        files: Vec::new(),
        diff: String::new(),
        truncated: false,
        note: Some(note.into()),
    }
}

async fn collect_untracked_paths(
    repo_root: &Path,
    data_dir: &Path,
) -> Result<(Vec<String>, bool), WorkspaceError> {
    let out = run_git(
        repo_root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )
    .await?;
    if !out.ok {
        return Ok((Vec::new(), false));
    }
    let truncated = out.truncated;
    let stdout = out.stdout;
    let paths = with_repo_paths(repo_root, data_dir, move |repo_paths| {
        let mut list = Vec::new();
        for rec in parse_porcelain_z(&stdout, repo_paths) {
            if rec.x == '?' && rec.y == '?' {
                list.push(rec.path.to_owned());
            }
        }
        list
    })
    .await?;
    Ok((paths, truncated))
}

fn count_untracked_lines(paths: &super::git_diff_filter::RepoPaths, rel: &str) -> u32 {
    let Some(file) = paths.worktree_file(rel) else {
        return 0;
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_UNTRACKED_LINE_COUNT_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.contains(&0)
        || is_probably_binary(&bytes)
    {
        return 0;
    }
    u32::try_from(
        bytes
            .split(|&b| b == b'\n')
            .count()
            .saturating_sub(usize::from(bytes.ends_with(b"\n"))),
    )
    .unwrap_or(u32::MAX)
}

async fn load_single_file_branch_diff(
    repo_root: &Path,
    data_dir: &Path,
    merge_base: &str,
    repo_rel: &str,
) -> Result<(String, bool), WorkspaceError> {
    check_diff_path(repo_root, data_dir, repo_rel).await?;
    let staged_out = run_git(
        repo_root,
        &["diff", "-M", "--name-status", "-z", "--cached", "--"],
    )
    .await?;
    verify_staged_rename_safety(repo_root, data_dir, repo_rel, staged_out).await?;

    let status_out = run_git(
        repo_root,
        &["diff", "-M", "--name-status", "-z", merge_base, "--"],
    )
    .await?;
    let pathspec =
        resolve_worktree_pathspec_from_status(repo_root, data_dir, repo_rel, status_out).await?;
    let mut args = vec![
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
    ];
    let revs = [merge_base];
    if !push_single_file_args(&mut args, &pathspec, &revs) {
        return build_untracked_preview(repo_root, data_dir, repo_rel).await;
    }

    run_single_file_full_diff(repo_root, data_dir, &args).await
}

async fn load_full_branch_diff(
    repo_root: &Path,
    data_dir: &Path,
    merge_base: &str,
    untracked: &[String],
) -> Result<(String, bool), WorkspaceError> {
    let status_args = ["diff", "-M", "--name-status", "-z", merge_base, "--"];
    let diff_args = [
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "-M",
        merge_base,
        "--",
    ];
    let (status_out, diff_out) = tokio::join!(
        run_git(repo_root, &status_args),
        run_git(repo_root, &diff_args),
    );
    let status_out = status_out?;
    let diff_out = diff_out?;
    if !diff_out.ok {
        return Err(WorkspaceError::Git(diff_out.message()));
    }
    let tainted_targets = if status_out.ok {
        collect_tainted_staged_targets(repo_root, data_dir, status_out).await?
    } else {
        HashSet::new()
    };
    let stripped = strip_tainted_diff_sections(diff_out.stdout, &tainted_targets);
    let (mut diff, mut truncated) = filtered_diff(repo_root, data_dir, stripped).await?;
    truncated |= diff_out.truncated;

    for rel in untracked {
        if truncated || diff.len() >= MAX_DIFF_BYTES {
            truncated = true;
            break;
        }
        let budget = MAX_DIFF_BYTES.saturating_sub(diff.len()).saturating_sub(1);
        let (piece, piece_capped) =
            build_confirmed_untracked_preview_budget(repo_root, data_dir, rel, budget).await?;
        if !piece.is_empty() {
            if !diff.is_empty() && !diff.ends_with('\n') {
                diff.push('\n');
            }
            diff.push_str(&piece);
        }
        if piece_capped {
            truncated = true;
            break;
        }
    }
    Ok((diff, truncated))
}

/// 读取当前分支相对切出/指定基线分支（`merge-base` 至当前工作区）的总体净改动。
pub(super) async fn load_git_branch_diff(
    dir: &Path,
    data_dir: &Path,
    base_ref: Option<&str>,
    path: Option<&str>,
    include_diff: bool,
) -> Result<GitBranchDiff, WorkspaceError> {
    let clean_path = path
        .filter(|s| !s.is_empty())
        .map(|raw| {
            let safe = ensure_safe_rel_path(raw)?;
            to_slash_path(Path::new(safe))
                .filter(|s| !s.is_empty())
                .ok_or_else(|| WorkspaceError::InvalidPath(format!("无效的文件路径: {raw}")))
        })
        .transpose()?;
    let Some(repo_root) = resolve_repo_root(dir).await? else {
        return Ok(empty_branch_diff(None, None, 0, "当前目录不是 Git 仓库"));
    };

    let current_branch = read_current_branch(&repo_root).await;
    let resolved_base = match base_ref.map(str::trim).filter(|s| !s.is_empty()) {
        Some(explicit) => Some(validate_ref_name(explicit)?.to_owned()),
        None => detect_base_ref(&repo_root, current_branch.as_deref()).await,
    };
    let Some(base) = resolved_base else {
        return Ok(empty_branch_diff(
            current_branch,
            None,
            0,
            "未找到可对比的基线分支",
        ));
    };

    let merge_base = match run_git_stdout(&repo_root, &["merge-base", &base, "HEAD"]).await {
        Ok(out) if !out.trim().is_empty() => out.trim().to_owned(),
        _ => {
            return Ok(empty_branch_diff(
                current_branch,
                Some(base.clone()),
                0,
                format!("无法定位与 {base} 的共同基线"),
            ));
        }
    };

    let count_range = format!("{merge_base}..HEAD");
    let commit_count = run_git_stdout(&repo_root, &["rev-list", "--count", &count_range])
        .await
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0);

    if let Some(p) = clean_path.as_deref() {
        let (diff, truncated) =
            load_single_file_branch_diff(&repo_root, data_dir, &merge_base, p).await?;
        return Ok(GitBranchDiff {
            current_branch,
            base_ref: Some(base),
            commit_count,
            files: Vec::new(),
            diff,
            truncated,
            note: None,
        });
    }

    if include_diff {
        let (untracked, untracked_capped) = collect_untracked_paths(&repo_root, data_dir).await?;
        let (diff, diff_capped) =
            load_full_branch_diff(&repo_root, data_dir, &merge_base, &untracked).await?;
        let note = diff
            .trim()
            .is_empty()
            .then(|| format!("相对 {base} 暂无改动"));
        return Ok(GitBranchDiff {
            current_branch,
            base_ref: Some(base),
            commit_count,
            files: Vec::new(),
            diff,
            truncated: diff_capped || untracked_capped,
            note,
        });
    }

    let status_args = [
        "diff",
        "--no-ext-diff",
        "-M",
        "--name-status",
        "-z",
        &merge_base,
        "--",
    ];
    let numstat_args = [
        "diff",
        "--no-ext-diff",
        "-M",
        "--numstat",
        "-z",
        &merge_base,
        "--",
    ];
    let (status_res, numstat_res, untracked_res) = tokio::join!(
        run_git_bounded(&repo_root, &status_args),
        run_git_bounded(&repo_root, &numstat_args),
        collect_untracked_paths(&repo_root, data_dir),
    );
    let (status_out, status_capped) = status_res?;
    let (numstat_out, numstat_capped) = numstat_res?;
    let (untracked, untracked_capped) = untracked_res?;

    let files = with_repo_paths(&repo_root, data_dir, move |paths| {
        let mut list = parse_commit_files(paths, &status_out, &numstat_out);
        let existing: HashSet<String> = list.iter().map(|f| f.path.clone()).collect();
        for rel in untracked {
            if existing.contains(&rel) {
                continue;
            }
            let additions = count_untracked_lines(paths, &rel);
            list.push(GitFileChange {
                path: rel,
                status: "?".into(),
                additions,
                deletions: 0,
            });
        }
        list
    })
    .await?;

    let note = files.is_empty().then(|| format!("相对 {base} 暂无改动"));
    Ok(GitBranchDiff {
        current_branch,
        base_ref: Some(base),
        commit_count,
        files,
        diff: String::new(),
        truncated: status_capped || numstat_capped || untracked_capped,
        note,
    })
}

#[cfg(test)]
#[path = "git_branch_diff_tests.rs"]
mod tests;
