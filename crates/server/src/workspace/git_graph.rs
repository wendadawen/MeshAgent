//! 工作区只读 Git 视图查询：本地与远程分支、未提交文件与 diff、按分支/关键词筛选的拓扑提交图、单次提交详情。

use std::path::Path;

use mesh_protocol::{GitBranchInfo, GitCommitDetail, GitCommitInfo, GitStatusFile};

use crate::workspace::files::ensure_safe_rel_path;
use crate::workspace::git::{
    GitOut, repo_relative_prefix_async, resolve_repo_root, run_git as run_git_raw, run_git_bounded,
    run_git_stdout as run_git,
};
use crate::workspace::git_diff_filter::{
    RepoPaths, SingleFilePathspec, filter_sensitive_diff, parse_commit_files, parse_porcelain_z,
    resolve_single_file_pathspec, with_repo_paths,
};
use crate::workspace::traits::{GitGraphData, WorkspaceError};

const MAX_COMMITS_LIMIT: u32 = 200;
pub(super) const MAX_DIFF_BYTES: usize = 256 * 1024;

/// 固定 7 行单提交记录格式（`%H/%h/%P/%at/%D/%an/%s` 均为 Git 保证单行字段，彻底消除 `\x1e`/`\x1f` 分隔符注入）。
const GRAPH_LOG_FORMAT: &str = "--format=%H%n%h%n%P%n%at%n%D%n%an%n%s";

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

pub(super) fn validate_sha(sha: &str) -> Result<&str, WorkspaceError> {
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

pub(super) fn validate_ref_name(name: &str) -> Result<&str, WorkspaceError> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.contains("..")
        || trimmed.contains('\0')
        || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(WorkspaceError::InvalidPath(format!("无效的分支名: {name}")));
    }
    Ok(trimmed)
}

pub(super) fn truncate_diff(raw: String) -> (String, bool) {
    let (prefix, cut) = crate::util::truncate_utf8_prefix(&raw, MAX_DIFF_BYTES);
    if cut {
        (prefix.to_owned(), true)
    } else {
        (raw, false)
    }
}

fn parse_track_counts(track: &str) -> (u32, u32) {
    let mut ahead = 0u32;
    let mut behind = 0u32;
    let inner = track.trim().trim_start_matches('[').trim_end_matches(']');
    for part in inner.split(',') {
        let p = part.trim();
        if let Some(n) = p.strip_prefix("ahead ") {
            ahead = n.trim().parse().unwrap_or(0);
        } else if let Some(n) = p.strip_prefix("behind ") {
            behind = n.trim().parse().unwrap_or(0);
        }
    }
    (ahead, behind)
}

pub(super) fn parse_status_files_z(status_out: &str, paths: &RepoPaths) -> Vec<GitStatusFile> {
    let mut files = Vec::new();
    for entry in parse_porcelain_z(status_out, paths) {
        let path = entry.path.to_owned();
        if entry.x == '?' && entry.y == '?' {
            files.push(GitStatusFile {
                path,
                status: "?".into(),
                staged: false,
            });
            continue;
        }
        if entry.x != ' ' {
            files.push(GitStatusFile {
                path: path.clone(),
                status: entry.x.to_string(),
                staged: true,
            });
        }
        if entry.y != ' ' {
            files.push(GitStatusFile {
                path,
                status: entry.y.to_string(),
                staged: false,
            });
        }
    }
    files
}

/// 读取当前目录所在仓库的分支列表（含本地/远程）、未提交改动与拓扑提交图。
pub(super) async fn load_git_graph(
    dir: &Path,
    data_dir: &Path,
    limit: u32,
    branch: Option<&str>,
    search: Option<&str>,
) -> Result<GitGraphData, WorkspaceError> {
    let max_n = limit.clamp(1, MAX_COMMITS_LIMIT).to_string();
    let Some(repo_root) = resolve_repo_root(dir).await? else {
        return Err(WorkspaceError::Git("当前目录不是 Git 仓库".into()));
    };

    let clean_branch = match branch.map(str::trim).filter(|s| !s.is_empty()) {
        Some(b) => Some(validate_ref_name(b)?),
        None => None,
    };
    let clean_search = search.map(str::trim).filter(|s| !s.is_empty());

    let mut args: Vec<String> = vec!["log".into()];
    if let Some(b) = clean_branch {
        args.push(b.to_owned());
    } else {
        args.push("--exclude=refs/stash".into());
        args.push("--all".into());
    }
    args.push("--topo-order".into());
    args.push("-n".into());
    args.push(max_n);
    if let Some(q) = clean_search {
        args.push("--regexp-ignore-case".into());
        args.push("--fixed-strings".into());
        args.push(format!("--grep={q}"));
    }
    args.push(GRAPH_LOG_FORMAT.into());
    args.push("--".into());
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();

    // 并发执行 status / branch / log，降低大仓库打开与刷新延迟。
    let (status_res, branch_res, log_res) = tokio::join!(
        run_git(&repo_root, &["status", "--porcelain", "-z", "-uall"]),
        run_git(
            &repo_root,
            &[
                "branch",
                "-a",
                "--format=%(HEAD)\t%(refname:short)\t%(objectname:short)\t%(refname)\t%(upstream:track)",
            ],
        ),
        run_git(&repo_root, &arg_refs),
    );
    let status_out = status_res?;
    let repo_prefix = repo_relative_prefix_async(&repo_root, dir)
        .await
        .map(|(_, prefix)| prefix)
        .filter(|s| !s.is_empty());
    let dirty_files = with_repo_paths(&repo_root, data_dir, move |paths| {
        parse_status_files_z(&status_out, paths)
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
        branches.push(GitBranchInfo {
            name: name.to_owned(),
            current,
            remote,
            ahead,
            behind,
        });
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
                branches,
                commits: Vec::new(),
            });
        }
        Err(err) => return Err(err),
    };

    let mut commits = parse_commits(&log_out);
    // 若搜索词像哈希前缀但 `--grep` 未命中提交信息，限定 `^{commit}` 补做精确匹配（兼容 SHA-256 64 位哈希，拒绝 blob/tree）。
    if commits.is_empty()
        && let Some(q) = clean_search
        && (4..=64).contains(&q.len())
        && q.chars().all(|c| c.is_ascii_hexdigit())
        && let Ok(commit_sha) = resolve_commit_sha(&repo_root, q).await
        && let Ok(single) = run_git(
            &repo_root,
            &["show", "-s", GRAPH_LOG_FORMAT, &commit_sha, "--"],
        )
        .await
    {
        let mut found = parse_commits(&single);
        if let Some(branch) = clean_branch
            && let Some(commit) = found.first()
            && run_git(
                &repo_root,
                &["merge-base", "--is-ancestor", &commit.sha, branch],
            )
            .await
            .is_err()
        {
            found.clear();
        }
        commits = found;
    }

    Ok(GitGraphData {
        current_branch,
        repo_prefix,
        dirty_files,
        dirty_dirs,
        branches,
        commits,
    })
}

fn parse_commits(log_out: &str) -> Vec<GitCommitInfo> {
    let lines: Vec<&str> = log_out
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut commits = Vec::new();
    for fields in lines.as_chunks::<7>().0 {
        let sha = fields[0].trim().to_owned();
        if sha.is_empty() {
            continue;
        }
        let short_sha = fields[1].trim().to_owned();
        let parents = fields[2]
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect();
        let timestamp = fields[3]
            .trim()
            .parse::<i64>()
            .unwrap_or(0)
            .saturating_mul(1000);
        let refs = fields[4]
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.strip_prefix("HEAD -> ").unwrap_or(s).to_owned())
            .collect();
        let author = fields[5].trim().to_owned();
        let message = fields[6].trim().to_owned();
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
    commits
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

async fn load_commit_single_file_diff_from_status(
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
        let (raw_diff, diff_capped) = run_git_bounded(repo_root, &diff_args).await?;
        let (diff, truncated) = filtered_diff(repo_root, data_dir, raw_diff).await?;
        return Ok(Some((diff, truncated || diff_capped)));
    }
    if !status_out.truncated {
        return Ok(None);
    }
    // 大提交 `--name-status` 超限截断且未命中前缀时：重叠 data_dir 直接 fail-closed，非重叠复核敏感路径后回退无 `-M` 单路径 diff。
    ensure_truncated_fallback_safe(repo_root, data_dir, &candidates).await?;
    for cand in &candidates {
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
        let (raw_diff, diff_capped) = run_git_bounded(repo_root, &fallback_args).await?;
        let (diff, truncated) = filtered_diff(repo_root, data_dir, raw_diff).await?;
        if !diff.trim().is_empty() || diff_capped {
            return Ok(Some((diff, truncated || diff_capped)));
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
    load_commit_single_file_diff_from_status(repo_root, data_dir, sha, status_out, candidates).await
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
        .map(ensure_safe_rel_path)
        .transpose()?;
    let Some(repo_root) = resolve_repo_root(dir).await? else {
        return Err(WorkspaceError::Git("当前目录不是 Git 仓库".into()));
    };
    // 严格解引用为真实 commit（拒绝敏感 blob/tree，剥离附注标签防污染 detail.sha 与 -z 流）。
    let commit_sha = resolve_commit_sha(&repo_root, sha).await?;
    if let Some(p) = clean_path {
        let mut candidates = Vec::with_capacity(2);
        if let Some((_, prefix)) = repo_relative_prefix_async(&repo_root, dir)
            .await
            .filter(|(_, s)| !s.is_empty())
        {
            let prefixed = format!("{prefix}/{p}");
            if prefixed != p {
                candidates.push(prefixed);
            }
        }
        candidates.push(p.to_owned());
        let (diff, truncated) =
            load_commit_single_file_diff(&repo_root, data_dir, &commit_sha, candidates)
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
