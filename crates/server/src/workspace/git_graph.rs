//! 工作区只读 Git 视图查询：本地与远程分支、未提交文件与 diff、按分支/关键词筛选的拓扑提交图、单次提交详情。

use std::path::Path;

use mesh_protocol::{GitBranchInfo, GitCommitDetail};

use crate::workspace::files::{ensure_safe_rel_path, to_slash_path};
use crate::workspace::git::{
    GitOut, repo_relative_prefix_async, resolve_repo_root, run_git as run_git_raw, run_git_bounded,
    run_git_stdout as run_git, run_single_file_full_diff,
};
use crate::workspace::git_diff_filter::{
    SingleFilePathspec, filter_sensitive_diff, parse_commit_files, resolve_single_file_pathspec,
    with_repo_paths,
};
use crate::workspace::git_file_diff::{UNTRACKED_COUNT_BUDGET, count_untracked_lines};
use crate::workspace::traits::{GitGraphData, WorkspaceError};

#[path = "git_graph_parse.rs"]
mod parse;
use parse::{
    MAX_DIFF_BYTES as PARSED_MAX_DIFF_BYTES, apply_numstat, parse_commits, parse_track_counts,
};
pub(super) use parse::{parse_status_files_z, truncate_diff, validate_ref_name, validate_sha};

const MAX_COMMITS_LIMIT: u32 = 200;
const MAX_GRAPH_SEARCH_BYTES: usize = 512;
pub(super) const MAX_DIFF_BYTES: usize = PARSED_MAX_DIFF_BYTES;

/// 固定 7 行单提交记录格式（`%(decorate:...,separator=%x1f)` 避免含逗号分支/标签名被截断）。
const GRAPH_LOG_FORMAT: &str =
    "--format=%H%n%h%n%P%n%at%n%(decorate:prefix=,suffix=,separator=%x1f)%n%an%n%s";

/// 将任意合法哈希/引用严格解引用为真实 commit 对象的完整哈希（拒绝 blob/tree，剥离附注标签）。
pub(super) async fn resolve_commit_sha(
    repo_root: &Path,
    rev: &str,
) -> Result<String, WorkspaceError> {
    let target = format!("{rev}^{{commit}}");
    let out = run_git(repo_root, &["rev-parse", "--verify", "--quiet", &target]).await?;
    let resolved = out.trim();
    if resolved.is_empty()
        || resolved.len() > 64
        || !resolved.chars().all(|c| c.is_ascii_hexdigit())
    {
        return Err(WorkspaceError::Git(format!("未找到对应的提交对象: {rev}")));
    }
    Ok(resolved.to_owned())
}

async fn is_commit_reachable_non_stash(repo_root: &Path, commit_sha: &str) -> bool {
    if run_git(
        repo_root,
        &["merge-base", "--is-ancestor", commit_sha, "HEAD"],
    )
    .await
    .is_ok()
    {
        return true;
    }
    let Ok(out) = run_git(
        repo_root,
        &[
            "for-each-ref",
            "--contains",
            commit_sha,
            "--format=%(refname)",
        ],
    )
    .await
    else {
        return false;
    };
    out.lines().any(|line| {
        let r = line.trim();
        !r.is_empty() && r != "refs/stash" && !r.starts_with("refs/stash/")
    })
}

/// 读取当前目录所在仓库的分支列表（含本地/远程）、未提交改动与拓扑提交图。
pub(super) async fn load_git_graph(
    dir: &Path,
    data_dir: &Path,
    limit: u32,
    branch: Option<&str>,
    search: Option<&str>,
    base_ref: Option<&str>,
) -> Result<GitGraphData, WorkspaceError> {
    let max_n = limit.clamp(1, MAX_COMMITS_LIMIT).to_string();
    let Some(repo_root) = resolve_repo_root(dir).await? else {
        return Err(WorkspaceError::Git("当前目录不是 Git 仓库".into()));
    };

    let clean_branch = match branch.map(str::trim).filter(|s| !s.is_empty()) {
        Some(b) => Some(validate_ref_name(b)?),
        None => None,
    };
    if let Some(q) = search {
        if q.contains('\0') {
            return Err(WorkspaceError::InvalidPath(
                "搜索关键词包含非法空字符".into(),
            ));
        }
        if q.len() > MAX_GRAPH_SEARCH_BYTES {
            return Err(WorkspaceError::InvalidPath(
                "搜索关键词超出长度上限（512 字节）".into(),
            ));
        }
    }
    let clean_search = search.map(str::trim).filter(|s| !s.is_empty());

    let scope: Vec<String> = match base_ref.map(str::trim).filter(|s| !s.is_empty()) {
        Some(base) => {
            let base = validate_ref_name(base)?;
            vec![format!("{base}..{}", clean_branch.unwrap_or("HEAD"))]
        }
        None => match clean_branch {
            Some(b) => vec![b.to_owned()],
            None => vec!["--exclude=refs/stash".into(), "--all".into()],
        },
    };
    let scope: Vec<&str> = scope.iter().map(String::as_str).collect();
    let grep = clean_search.map(|q| format!("--grep={q}"));
    let mut log_args = [&["log"], scope.as_slice(), &["--topo-order", "-n", &max_n]].concat();
    if let Some(grep) = grep.as_deref() {
        log_args.extend(["--regexp-ignore-case", "--fixed-strings", grep]);
    }
    let mut unpushed_args = log_args.clone();
    unpushed_args.extend(["--format=%H", "--not", "--remotes", "--"]);
    log_args.extend(["--decorate=short", GRAPH_LOG_FORMAT, "--"]);
    let count_args = [&["rev-list", "--count"], scope.as_slice(), &["--"]].concat();

    let unstaged_args = ["diff", "--no-ext-diff", "-M", "--numstat", "-z", "--"];
    let staged_args = [
        "diff",
        "--no-ext-diff",
        "--cached",
        "-M",
        "--numstat",
        "-z",
        "--",
    ];

    // 各项查询并发执行，降低大仓库打开与刷新延迟。
    let (status_res, branch_res, log_res, unstaged_res, staged_res, unpushed_res, count_res) = tokio::join!(
        super::git::status(&repo_root),
        run_git(
            &repo_root,
            &[
                "branch",
                "-a",
                "--format=%(HEAD)\t%(refname:short)\t%(objectname:short)\t%(refname)\t%(upstream:track)\t%(upstream:short)",
            ],
        ),
        run_git(&repo_root, &log_args),
        run_git(&repo_root, &unstaged_args),
        run_git(&repo_root, &staged_args),
        run_git(&repo_root, &unpushed_args),
        run_git(&repo_root, &count_args),
    );
    // 增删数读不到时只缺数字，不影响改动清单。
    let numstat = |res: Result<String, WorkspaceError>| {
        res.unwrap_or_else(|err| {
            tracing::warn!("读取 Git 改动行数失败: {err}");
            String::new()
        })
    };
    let (unstaged_numstat, staged_numstat) = (numstat(unstaged_res), numstat(staged_res));
    let status_out = status_res?;
    let modules = super::git::module_changes(&repo_root, data_dir, "").await?;
    let repo_prefix = repo_relative_prefix_async(&repo_root, dir)
        .await
        .map(|(_, prefix)| prefix)
        .filter(|s| !s.is_empty());
    let dirty_files = with_repo_paths(&repo_root, data_dir, move |paths| {
        let mut files = parse_status_files_z(&status_out, paths);
        files.extend(parse_status_files_z(&modules, paths));
        apply_numstat(&mut files, false, &unstaged_numstat);
        apply_numstat(&mut files, true, &staged_numstat);
        let mut budget = UNTRACKED_COUNT_BUDGET;
        for file in files.iter_mut().filter(|f| f.status == "?") {
            file.additions = count_untracked_lines(paths, &file.path, &mut budget).unwrap_or(0);
        }
        files
    })
    .await?;
    let dirty_dirs =
        super::git_diff_filter::collect_session_dirty_dirs(repo_prefix.as_deref(), &dirty_files);
    let branch_out = match branch_res {
        Ok(out) => out,
        Err(err) => {
            tracing::warn!("读取 Git 分支列表失败: {err}");
            String::new()
        }
    };

    let mut current_branch = None;
    let mut detached_sha = None;
    let mut branches = Vec::new();
    for line in branch_out.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 4 {
            continue;
        }
        let head = parts[0].trim();
        let name = parts[1].trim();
        let full_ref = parts[3].trim();
        let track = parts.get(4).copied().unwrap_or("");
        // 分离 HEAD 时这一行的引用名是一段说明文字而不是 `refs/…`。
        if head == "*" && !full_ref.starts_with("refs/") {
            detached_sha = Some(parts[2].trim().to_owned());
        }
        if name.is_empty()
            || !full_ref.starts_with("refs/")
            || name.ends_with("/HEAD")
            || full_ref.ends_with("/HEAD")
        {
            continue;
        }
        let remote = full_ref.starts_with("refs/remotes/");
        let current = !remote && head == "*";
        if current {
            current_branch = Some(name.to_owned());
        }
        let (ahead, behind) = parse_track_counts(track);
        let upstream = parts
            .get(5)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && track.trim() != "[gone]")
            .map(ToOwned::to_owned);
        branches.push(GitBranchInfo {
            name: name.to_owned(),
            current,
            remote,
            ahead,
            behind,
            upstream,
        });
    }

    if current_branch.is_none()
        && let Ok(sym) = run_git(&repo_root, &["symbolic-ref", "--short", "HEAD"]).await
    {
        let unborn = sym.trim();
        if !unborn.is_empty() {
            current_branch = Some(unborn.to_owned());
        }
    }

    let log_out = match log_res {
        Ok(out) => out,
        Err(WorkspaceError::Git(msg))
            if msg.contains("does not have any commits yet")
                || msg.contains("unknown revision")
                || msg.contains("bad revision") =>
        {
            return Ok(GitGraphData {
                current_branch,
                repo_prefix,
                dirty_files,
                dirty_dirs,
                detached_sha,
                branches,
                commits: Vec::new(),
                total_commits: 0,
            });
        }
        Err(err) => return Err(err),
    };

    let mut commits = parse_commits(&log_out);
    // 未推送一次查完；查不到时只缺空心点，不影响提交列表。
    let unpushed = unpushed_res.unwrap_or_else(|err| {
        tracing::warn!("读取 Git 未推送提交失败: {err}");
        String::new()
    });
    let unpushed: std::collections::HashSet<&str> = unpushed.lines().collect();
    for commit in &mut commits {
        commit.unpushed = unpushed.contains(commit.sha.as_str());
    }
    let total_commits = count_res
        .ok()
        .and_then(|out| out.trim().parse().ok())
        .unwrap_or(0);
    // 若搜索词像哈希前缀但 `--grep` 未命中提交信息，限定 `^{commit}` 补做精确匹配（兼容 SHA-256 64 位哈希，拒绝 blob/tree）。
    if commits.is_empty()
        && let Some(q) = clean_search
        && (4..=64).contains(&q.len())
        && q.chars().all(|c| c.is_ascii_hexdigit())
        && let Ok(commit_sha) = resolve_commit_sha(&repo_root, q).await
        && let Ok(single) = run_git(
            &repo_root,
            &[
                "show",
                "-s",
                "--decorate=short",
                GRAPH_LOG_FORMAT,
                &commit_sha,
                "--",
            ],
        )
        .await
    {
        let mut found = parse_commits(&single);
        if let Some(commit) = found.first() {
            let visible = if let Some(branch) = clean_branch {
                run_git(
                    &repo_root,
                    &["merge-base", "--is-ancestor", &commit.sha, branch],
                )
                .await
                .is_ok()
            } else {
                is_commit_reachable_non_stash(&repo_root, &commit.sha).await
            };
            if !visible {
                found.clear();
            }
        }
        if let Some(commit) = found.first_mut() {
            let args = [
                "rev-list",
                "-n",
                "1",
                &commit.sha,
                "--not",
                "--remotes",
                "--",
            ];
            commit.unpushed = run_git(&repo_root, &args)
                .await
                .is_ok_and(|out| !out.trim().is_empty());
        }
        commits = found;
    }

    Ok(GitGraphData {
        current_branch,
        repo_prefix,
        dirty_files,
        dirty_dirs,
        detached_sha,
        branches,
        commits,
        total_commits,
    })
}

pub(super) async fn check_diff_path(
    repo: &Path,
    data: &Path,
    path: &str,
) -> Result<(), WorkspaceError> {
    let path = path.to_owned();
    if with_repo_paths(repo, data, move |paths| paths.sensitive(&path)).await? {
        return Err(WorkspaceError::FileAccessDenied(
            "禁止查看受保护的敏感凭据文件差异".into(),
        ));
    }
    Ok(())
}

/// 大提交/大工作区 `--name-status -z` 超限截断且未命中前缀时的统一兜底守卫：
/// 仓库与 `data_dir` 重叠时无法排除截断尾部存在敏感文件重命名，必须 fail-closed 拒绝；
/// 不重叠时逐项复核候选路径本身非敏感后放行回退无 `-M` 单路径 diff。
pub(super) async fn ensure_truncated_fallback_safe(
    repo: &Path,
    data: &Path,
    candidates: &[String],
) -> Result<(), WorkspaceError> {
    let cands = candidates.to_vec();
    let denied = with_repo_paths(repo, data, move |paths| {
        if paths.overlaps_data_dir() {
            return Some("变更集过大且仓库与 Hub 数据目录重叠，无法核验重命名来源，已拒绝查看差异");
        }
        if cands.iter().any(|p| paths.sensitive(p)) {
            return Some("禁止查看受保护的敏感凭据文件差异");
        }
        None
    })
    .await?;
    if let Some(reason) = denied {
        return Err(WorkspaceError::FileAccessDenied(reason.into()));
    }
    Ok(())
}

pub(super) async fn filtered_diff(
    repo: &Path,
    data: &Path,
    raw: String,
) -> Result<(String, bool), WorkspaceError> {
    with_repo_paths(repo, data, move |paths| {
        truncate_diff(filter_sensitive_diff(paths, raw))
    })
    .await
}

/// 向 `git diff` / `git show` 参数列表追加单文件（含重命名配对）`-M` 与 `-- <path...>` 参数；未命中变更返回 `false`。
pub(super) fn push_single_file_args<'a>(
    args: &mut Vec<&'a str>,
    spec: &'a SingleFilePathspec,
    revs: &[&'a str],
) -> bool {
    match spec {
        SingleFilePathspec::Untouched => false,
        SingleFilePathspec::Single(target) => {
            args.extend_from_slice(revs);
            args.push("--");
            args.push(target.as_str());
            true
        }
        SingleFilePathspec::Renamed { old_path, new_path } => {
            args.push("-M");
            args.extend_from_slice(revs);
            args.push("--");
            args.push(old_path.as_str());
            args.push(new_path.as_str());
            true
        }
    }
}

async fn load_commit_single_file_diff_inner(
    repo_root: &Path,
    data_dir: &Path,
    sha: &str,
    status_out: GitOut,
    candidates: Vec<String>,
) -> Result<Option<(String, bool)>, WorkspaceError> {
    if !status_out.ok {
        return Err(WorkspaceError::Git(status_out.message()));
    }
    let spec =
        resolve_single_file_pathspec(repo_root, data_dir, status_out.stdout, candidates.clone())
            .await?;
    let mut diff_args: Vec<&str> = vec![
        "--literal-pathspecs",
        "show",
        "-m",
        "--first-parent",
        "--format=",
        "--patch",
        "--no-ext-diff",
        "--no-textconv",
    ];
    if push_single_file_args(&mut diff_args, &spec, &[sha]) {
        let res = run_single_file_full_diff(repo_root, data_dir, &diff_args).await?;
        return Ok(Some(res));
    }
    if !status_out.truncated {
        return Ok(None);
    }
    let fallback_cands = &candidates;
    ensure_truncated_fallback_safe(repo_root, data_dir, fallback_cands).await?;
    for cand in fallback_cands {
        let fallback_args = [
            "--literal-pathspecs",
            "show",
            "-m",
            "--first-parent",
            "--format=",
            "--patch",
            "--no-ext-diff",
            "--no-textconv",
            sha,
            "--",
            cand.as_str(),
        ];
        let (diff, truncated) =
            run_single_file_full_diff(repo_root, data_dir, &fallback_args).await?;
        if !diff.trim().is_empty() || truncated {
            return Ok(Some((diff, truncated)));
        }
    }
    Ok(None)
}

/// 按单个提交 `sha` 拉取候选路径对应的重命名感知单文件有界 Diff（未触及该文件返回 `Ok(None)`）。
pub(super) async fn load_commit_single_file_diff(
    repo_root: &Path,
    data_dir: &Path,
    sha: &str,
    candidates: Vec<String>,
) -> Result<Option<(String, bool)>, WorkspaceError> {
    let status_out = run_git_raw(
        repo_root,
        &[
            "show",
            "-m",
            "--first-parent",
            "-M",
            "--name-status",
            "-z",
            "--format=",
            sha,
            "--",
        ],
    )
    .await?;
    load_commit_single_file_diff_inner(repo_root, data_dir, sha, status_out, candidates).await
}

/// 读取单次提交的作者、时间、完整消息、变更文件列表与有界 diff 原文。
/// 传入 `path` 时先通过全量 `-M --name-status -z` 解析重命名配对并拦截敏感源/目标路径，再按单文件拉取有界 diff。
pub(super) async fn load_git_commit_detail(
    dir: &Path,
    data_dir: &Path,
    sha: &str,
    path: Option<&str>,
) -> Result<GitCommitDetail, WorkspaceError> {
    let sha = validate_sha(sha)?;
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
        return Err(WorkspaceError::Git("当前目录不是 Git 仓库".into()));
    };
    // 严格解引用为真实 commit（拒绝敏感 blob/tree，剥离附注标签防污染 detail.sha 与 -z 流）。
    let commit_sha = resolve_commit_sha(&repo_root, sha).await?;
    if let Some(p) = clean_path {
        let (diff, truncated) =
            load_commit_single_file_diff(&repo_root, data_dir, &commit_sha, vec![p])
                .await?
                .unwrap_or_default();
        return Ok(GitCommitDetail {
            sha: commit_sha,
            author: String::new(),
            timestamp: 0,
            message: String::new(),
            files: Vec::new(),
            diff,
            truncated,
        });
    }
    let meta_args = ["show", "-s", "--format=%H%n%an%n%at%n%B", &commit_sha, "--"];
    let status_args = [
        "show",
        "-m",
        "--first-parent",
        "-M",
        "--name-status",
        "-z",
        "--format=",
        &commit_sha,
        "--",
    ];
    let numstat_args = [
        "show",
        "-m",
        "--first-parent",
        "-M",
        "--numstat",
        "-z",
        "--format=",
        &commit_sha,
        "--",
    ];
    let (meta_res, status_res, numstat_res) = tokio::join!(
        run_git(&repo_root, &meta_args),
        run_git_bounded(&repo_root, &status_args),
        run_git_bounded(&repo_root, &numstat_args),
    );
    let meta_out = meta_res?;
    let fields: Vec<&str> = meta_out.splitn(4, '\n').collect();
    if fields.len() < 4 {
        return Err(WorkspaceError::Git("解析提交元信息失败".into()));
    }
    let full_sha = fields[0].trim().to_owned();
    let author = fields[1].trim().to_owned();
    let timestamp = fields[2]
        .trim()
        .parse::<i64>()
        .unwrap_or(0)
        .saturating_mul(1000);
    let message = fields[3].trim().to_owned();

    let (status_out, status_capped) = status_res?;
    let (numstat_out, numstat_capped) = numstat_res?;
    let files = with_repo_paths(&repo_root, data_dir, move |paths| {
        parse_commit_files(paths, &status_out, &numstat_out)
    })
    .await?;

    Ok(GitCommitDetail {
        sha: full_sha,
        author,
        timestamp,
        message,
        files,
        diff: String::new(),
        truncated: status_capped || numstat_capped,
    })
}

#[cfg(test)]
#[path = "git_graph_tests.rs"]
mod tests;
