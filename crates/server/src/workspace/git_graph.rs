//! 工作区只读 Git 视图查询：本地与远程分支、未提交文件与 diff、按分支/关键词筛选的拓扑提交图、单次提交详情。

use std::path::Path;

use mesh_protocol::{GitBranchInfo, GitCommitDetail, GitCommitInfo, GitStatusFile};

use crate::workspace::files::ensure_safe_rel_path;
use crate::workspace::git::{resolve_repo_root, run_git_bounded, run_git_stdout as run_git};
use crate::workspace::git_diff_filter::{
    RepoPaths, filter_sensitive_diff, parse_commit_files, parse_porcelain_z, with_repo_paths,
};
use crate::workspace::traits::{GitGraphData, WorkspaceError};

const MAX_COMMITS_LIMIT: u32 = 200;
const MAX_DIFF_BYTES: usize = 256 * 1024;

fn validate_sha(sha: &str) -> Result<&str, WorkspaceError> {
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
    let (prefix, cut) =
        crate::workspace::bg_tasks::guard::truncate_utf8_prefix(&raw, MAX_DIFF_BYTES);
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
    args.push("--format=%H%x1f%h%x1f%P%x1f%an%x1f%at%x1f%s%x1f%D%x1e".into());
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
    let canon_repo = std::fs::canonicalize(&repo_root).unwrap_or_else(|_| repo_root.clone());
    let dirty_files = with_repo_paths(&repo_root, data_dir, move |paths| {
        parse_status_files_z(&status_out, paths)
    })
    .await?;
    let dirty_dirs =
        super::git_branch_diff::collect_session_dirty_dirs(&canon_repo, dir, &dirty_files);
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
        if name.is_empty() || name.ends_with("/HEAD") || full_ref.ends_with("/HEAD") {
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
                || msg.contains("unknown revision") =>
        {
            return Ok(GitGraphData {
                current_branch,
                dirty_files,
                dirty_dirs,
                branches,
                commits: Vec::new(),
            });
        }
        Err(err) => return Err(err),
    };

    let mut commits = parse_commits(&log_out);
    // 若搜索词像哈希前缀但 `--grep` 未命中提交信息，补做一次精确前缀匹配。
    if commits.is_empty()
        && let Some(q) = clean_search
        && q.len() >= 4
        && q.len() <= 40
        && q.chars().all(|c| c.is_ascii_hexdigit())
        && let Ok(single) = run_git(
            &repo_root,
            &[
                "show",
                "-s",
                "--format=%H%x1f%h%x1f%P%x1f%an%x1f%at%x1f%s%x1f%D%x1e",
                q,
            ],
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
        dirty_files,
        dirty_dirs,
        branches,
        commits,
    })
}

fn parse_commits(log_out: &str) -> Vec<GitCommitInfo> {
    let mut commits = Vec::new();
    for rec in log_out.split('\x1e') {
        let trimmed = rec.trim();
        if trimmed.is_empty() {
            continue;
        }
        let fields: Vec<&str> = trimmed.split('\x1f').collect();
        if fields.len() < 6 {
            continue;
        }
        let sha = fields[0].trim().to_owned();
        if sha.is_empty() {
            continue;
        }
        let short_sha = fields[1].trim().to_owned();
        let parents = fields[2]
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect();
        let author = fields[3].trim().to_owned();
        let timestamp = fields[4].trim().parse::<i64>().unwrap_or(0) * 1000;
        let message = fields[5].trim().to_owned();
        let refs = fields
            .get(6)
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.strip_prefix("HEAD -> ").unwrap_or(s).to_owned())
                    .collect()
            })
            .unwrap_or_default();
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

async fn filtered_diff(
    repo: &Path,
    data: &Path,
    raw: String,
) -> Result<(String, bool), WorkspaceError> {
    with_repo_paths(repo, data, move |paths| {
        truncate_diff(filter_sensitive_diff(paths, raw))
    })
    .await
}

/// 当会话 cwd 位于 Git 仓库子目录且调用方传入的是相对 cwd 的路径时，自动换算为仓库根相对路径。
fn rebase_subdir_git_path(repo_root: &Path, dir: &Path, rel: &str) -> String {
    let canon_root = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let canon_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let Ok(sub) = canon_dir.strip_prefix(&canon_root) else {
        return rel.to_string();
    };
    if sub.as_os_str().is_empty() {
        return rel.to_string();
    }
    if !canon_root.join(rel).exists() && canon_dir.join(rel).exists() {
        return sub.join(rel).to_string_lossy().replace('\\', "/");
    }
    rel.to_string()
}

/// 读取工作区未提交改动（已暂存或未暂存）的有界 diff；对未跟踪新文件自动拼出新增预览（严禁读取敏感凭据）。
pub(super) async fn load_git_diff(
    dir: &Path,
    data_dir: &Path,
    path: Option<&str>,
    staged: bool,
    ignore_whitespace: bool,
) -> Result<(String, bool), WorkspaceError> {
    let clean_path = path
        .filter(|s| !s.is_empty())
        .map(ensure_safe_rel_path)
        .transpose()?;
    let repo_root = resolve_repo_root(dir).await?;
    let resolved_path: Option<String> = match (clean_path, repo_root.as_deref()) {
        (Some(p), Some(root)) => Some(rebase_subdir_git_path(root, dir, p)),
        (Some(p), None) => Some(p.to_string()),
        (None, _) => None,
    };
    let check_base = repo_root.as_deref().unwrap_or(dir);
    if let Some(p) = resolved_path.as_deref() {
        check_diff_path(check_base, data_dir, p).await?;
    }
    let Some(repo_root) = repo_root else {
        return Ok((String::new(), false));
    };
    let mut args = vec![
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
    ];
    if staged {
        args.push("--cached");
    }
    if ignore_whitespace {
        args.push("-w");
    }
    if let Some(p) = resolved_path.as_deref() {
        args.push("--");
        args.push(p);
    }
    let (raw, capped) = run_git_bounded(&repo_root, &args).await?;
    if capped || !raw.trim().is_empty() {
        let (diff, truncated) = filtered_diff(&repo_root, data_dir, raw).await?;
        return Ok((diff, capped || truncated));
    }
    // 仅在合法 Git 仓库内对未跟踪常规非敏感文本文件生成新增预览（兼容被 .gitignore 忽略的本地新建测试文件；严格校验软链接逃逸、敏感黑名单与读取上限）。
    if !staged && let Some(p) = resolved_path.as_deref() {
        // 空 diff 也可能表示文件未变化，不能直接把完整内容当成新增预览；必须经 git ls-files --others 确认为未跟踪文件。
        let mut untracked = run_git(
            &repo_root,
            &[
                "--literal-pathspecs",
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                p,
            ],
        )
        .await?;
        if untracked.strip_suffix('\0') != Some(p) {
            untracked = run_git(
                &repo_root,
                &["--literal-pathspecs", "ls-files", "--others", "-z", "--", p],
            )
            .await?;
        }
        if untracked.strip_suffix('\0') != Some(p) {
            return Ok((String::new(), false));
        }
        let p = p.to_owned();
        return with_repo_paths(&repo_root, data_dir, move |paths| {
            use std::io::Read;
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
        .await;
    }
    Ok((String::new(), false))
}

pub(super) async fn load_patch_with_files(
    repo_root: &Path,
    data_dir: &Path,
    status_out: String,
    numstat_out: String,
    raw_diff: String,
) -> Result<(Vec<mesh_protocol::GitFileChange>, String, bool), WorkspaceError> {
    let (files, (diff, truncated)) = with_repo_paths(repo_root, data_dir, move |paths| {
        (
            parse_commit_files(paths, &status_out, &numstat_out),
            truncate_diff(filter_sensitive_diff(paths, raw_diff)),
        )
    })
    .await?;
    Ok((files, diff, truncated))
}

/// 读取单次提交的作者、时间、完整消息、变更文件列表与有界 diff 原文。
/// 传入 `path` 时仅按单文件拉取有界 diff（跳过元信息与全量文件列表），避免被同提交内的大文件截断连累。
pub(super) async fn load_git_commit_detail(
    dir: &Path,
    data_dir: &Path,
    sha: &str,
    path: Option<&str>,
    ignore_whitespace: bool,
) -> Result<GitCommitDetail, WorkspaceError> {
    let sha = validate_sha(sha)?;
    let clean_path = path
        .filter(|s| !s.is_empty())
        .map(ensure_safe_rel_path)
        .transpose()?;
    let Some(repo_root) = resolve_repo_root(dir).await? else {
        return Err(WorkspaceError::Git("当前目录不是 Git 仓库".into()));
    };
    if let Some(p) = clean_path {
        check_diff_path(&repo_root, data_dir, p).await?;
        let mut diff_args = vec![
            "--literal-pathspecs",
            "show",
            "--format=",
            "--patch",
            "--no-ext-diff",
            "--no-textconv",
        ];
        if ignore_whitespace {
            diff_args.push("-w");
        }
        diff_args.extend([sha, "--", p]);
        let (raw_diff, diff_capped) = run_git_bounded(&repo_root, &diff_args).await?;
        let (diff, truncated) = filtered_diff(&repo_root, data_dir, raw_diff).await?;
        return Ok(GitCommitDetail {
            sha: sha.to_owned(),
            author: String::new(),
            timestamp: 0,
            message: String::new(),
            files: Vec::new(),
            diff,
            truncated: truncated || diff_capped,
        });
    }
    let meta_args = ["show", "-s", "--format=%H%x1f%an%x1f%at%x1f%B", sha];
    let status_args = ["show", "--name-status", "-z", "--format=", sha];
    let numstat_args = ["show", "--numstat", "-z", "--format=", sha];
    let mut diff_args = vec![
        "show",
        "--format=",
        "--patch",
        "--no-ext-diff",
        "--no-textconv",
    ];
    if ignore_whitespace {
        diff_args.push("-w");
    }
    diff_args.push(sha);
    let (meta_res, status_res, numstat_res, diff_res) = tokio::join!(
        run_git(&repo_root, &meta_args),
        run_git_bounded(&repo_root, &status_args),
        run_git_bounded(&repo_root, &numstat_args),
        run_git_bounded(&repo_root, &diff_args),
    );
    let meta_out = meta_res?;
    let fields: Vec<&str> = meta_out.splitn(4, '\x1f').collect();
    if fields.len() < 4 {
        return Err(WorkspaceError::Git("解析提交元信息失败".into()));
    }
    let full_sha = fields[0].trim().to_owned();
    let author = fields[1].trim().to_owned();
    let timestamp = fields[2].trim().parse::<i64>().unwrap_or(0) * 1000;
    let message = fields[3].trim().to_owned();

    let (mut status_out, mut status_capped) = status_res?;
    let (mut numstat_out, mut numstat_capped) = numstat_res?;
    let (raw_diff, diff_capped) = diff_res?;
    // 合并提交默认 combined diff 下 `--numstat` 常为空，回退到 `--first-parent -m` 获取文件清单。
    if numstat_out.is_empty() && !raw_diff.is_empty() {
        let m_status = [
            "show",
            "-m",
            "--first-parent",
            "--name-status",
            "-z",
            "--format=",
            sha,
        ];
        let m_numstat = [
            "show",
            "-m",
            "--first-parent",
            "--numstat",
            "-z",
            "--format=",
            sha,
        ];
        let (ms, mn) = tokio::join!(
            run_git_bounded(&repo_root, &m_status),
            run_git_bounded(&repo_root, &m_numstat),
        );
        if let Ok((out, cap)) = ms {
            status_out = out;
            status_capped = cap;
        }
        if let Ok((out, cap)) = mn {
            numstat_out = out;
            numstat_capped = cap;
        }
    }
    let (files, diff, truncated) =
        load_patch_with_files(&repo_root, data_dir, status_out, numstat_out, raw_diff).await?;
    let truncated = truncated || diff_capped || status_capped || numstat_capped;

    Ok(GitCommitDetail {
        sha: full_sha,
        author,
        timestamp,
        message,
        files,
        diff,
        truncated,
    })
}
