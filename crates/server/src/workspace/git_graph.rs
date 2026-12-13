//! 工作区只读 Git 视图查询：本地与远程分支、未提交文件与 diff、按分支/关键词筛选的拓扑提交图、单次提交详情。

use std::path::Path;

use mesh_protocol::{GitBranchInfo, GitCommitDetail, GitCommitInfo, GitFileChange, GitStatusFile};

use crate::workspace::external_files;
use crate::workspace::git::{resolve_repo_root, run_git_stdout as run_git};
use crate::workspace::git_diff_filter::{filter_sensitive_diff, is_repo_path_sensitive};
use crate::workspace::traits::{GitGraphData, WorkspaceError};

const MAX_COMMITS_LIMIT: u32 = 200;
const MAX_DIFF_BYTES: usize = 128 * 1024;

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

fn validate_ref_name(name: &str) -> Result<&str, WorkspaceError> {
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

fn validate_rel_path(path: &str) -> Result<&str, WorkspaceError> {
    let trimmed = path.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.starts_with('/')
        || trimmed.starts_with(':')
        || trimmed.contains("..")
        || trimmed.contains('\0')
    {
        return Err(WorkspaceError::InvalidPath(format!(
            "无效的文件路径: {path}"
        )));
    }
    Ok(path)
}

fn truncate_diff(raw: String) -> (String, bool) {
    if raw.len() > MAX_DIFF_BYTES {
        let mut end = MAX_DIFF_BYTES;
        while end > 0 && !raw.is_char_boundary(end) {
            end -= 1;
        }
        (raw[..end].to_owned(), true)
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

pub(super) fn parse_status_files_z(
    status_out: &str,
    repo_root: &Path,
    data_dir: &Path,
) -> Vec<GitStatusFile> {
    let mut files = Vec::new();
    let mut entries = status_out.split('\0');
    while let Some(entry) = entries.next() {
        if entry.len() < 4 {
            continue;
        }
        let bytes = entry.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        if bytes[2] != b' ' {
            continue;
        }
        let path = entry[3..].to_owned();
        let orig_path = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            entries.next()
        } else {
            None
        };
        if path.is_empty()
            || is_repo_path_sensitive(repo_root, data_dir, &path)
            || orig_path.is_some_and(|orig| is_repo_path_sensitive(repo_root, data_dir, orig))
        {
            continue;
        }
        if x == '?' && y == '?' {
            files.push(GitStatusFile {
                path,
                status: "?".into(),
                staged: false,
            });
            continue;
        }
        if x != ' ' {
            files.push(GitStatusFile {
                path: path.clone(),
                status: x.to_string(),
                staged: true,
            });
        }
        if y != ' ' {
            files.push(GitStatusFile {
                path,
                status: y.to_string(),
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
    let dirty_files = parse_status_files_z(&status_out, &repo_root, data_dir);
    let dirty_count = dirty_files.len() as u32;
    let branch_out = branch_res.unwrap_or_default();

    let mut current_branch = None;
    let mut branches = Vec::new();
    for line in branch_out.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 4 {
            continue;
        }
        let head = parts[0].trim();
        let name = parts[1].trim();
        let sha = parts[2].trim();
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
            head_sha: sha.to_owned(),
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
                dirty_count,
                dirty_files,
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
        commits = parse_commits(&single);
    }

    Ok(GitGraphData {
        current_branch,
        dirty_count,
        dirty_files,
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
            .filter(|s| !s.is_empty())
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

/// 读取工作区未提交改动（已暂存或未暂存）的有界 diff；对未跟踪新文件自动拼出新增预览（严禁读取敏感凭据）。
pub(super) async fn load_git_diff(
    dir: &Path,
    data_dir: &Path,
    path: Option<&str>,
    staged: bool,
) -> Result<(String, bool), WorkspaceError> {
    let clean_path = match path.filter(|s| !s.is_empty()) {
        Some(p) => Some(validate_rel_path(p)?),
        None => None,
    };
    let repo_root = resolve_repo_root(dir).await?;
    let check_base = repo_root.as_deref().unwrap_or(dir);
    if let Some(p) = clean_path {
        let joined = check_base.join(p);
        let check_path = tokio::fs::canonicalize(&joined).await.unwrap_or(joined);
        if external_files::is_sensitive_path(&check_path, data_dir) {
            return Err(WorkspaceError::FileAccessDenied(
                "禁止查看受保护的敏感凭据文件差异".into(),
            ));
        }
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
    if let Some(p) = clean_path {
        args.push("--");
        args.push(p);
    }
    let raw = run_git(&repo_root, &args).await?;
    if !raw.trim().is_empty() {
        return Ok(truncate_diff(filter_sensitive_diff(
            &repo_root, data_dir, raw,
        )));
    }
    // 仅在合法 Git 仓库内对未跟踪常规非敏感文本文件生成新增预览（严格校验软链接逃逸、敏感黑名单与读取上限）。
    if !staged && let Some(p) = clean_path {
        // 空 diff 也可能表示文件未变化，不能直接把完整内容当成新增预览。
        let untracked = run_git(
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
            return Ok((String::new(), false));
        }
        let full = repo_root.join(p);
        if let Ok(meta) = tokio::fs::symlink_metadata(&full).await
            && meta.file_type().is_file()
            && let (Ok(canon_root), Ok(canon_full)) = (
                tokio::fs::canonicalize(&repo_root).await,
                tokio::fs::canonicalize(&full).await,
            )
            && canon_full.starts_with(&canon_root)
            && !external_files::is_sensitive_path(&canon_full, data_dir)
            && let Ok(file) = tokio::fs::File::open(&canon_full).await
        {
            use tokio::io::AsyncReadExt;
            let mut bytes = Vec::new();
            if file
                .take((MAX_DIFF_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .await
                .is_ok()
                && !bytes[..bytes.len().min(4096)].contains(&0)
            {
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
                return Ok(truncate_diff(synthetic));
            }
        }
    }
    Ok((String::new(), false))
}

/// 读取单次提交的作者、时间、完整消息、变更文件列表与有界 diff 原文。
pub(super) async fn load_git_commit_detail(
    dir: &Path,
    data_dir: &Path,
    sha: &str,
) -> Result<GitCommitDetail, WorkspaceError> {
    let sha = validate_sha(sha)?;
    let Some(repo_root) = resolve_repo_root(dir).await? else {
        return Err(WorkspaceError::Git("当前目录不是 Git 仓库".into()));
    };
    let meta_out = run_git(
        &repo_root,
        &["show", "-s", "--format=%H%x1f%an%x1f%at%x1f%B", sha],
    )
    .await?;
    let fields: Vec<&str> = meta_out.splitn(4, '\x1f').collect();
    if fields.len() < 4 {
        return Err(WorkspaceError::Git("解析提交元信息失败".into()));
    }
    let full_sha = fields[0].trim().to_owned();
    let author = fields[1].trim().to_owned();
    let timestamp = fields[2].trim().parse::<i64>().unwrap_or(0) * 1000;
    let message = fields[3].trim().to_owned();

    let status_out = run_git(&repo_root, &["show", "--name-status", "--format=", sha])
        .await
        .unwrap_or_default();
    let mut status_map = std::collections::HashMap::new();
    for line in status_out.lines() {
        let mut parts = line.split('\t');
        let st = parts.next().unwrap_or("").trim();
        let path = parts.next_back().unwrap_or("").trim();
        if !st.is_empty() && !path.is_empty() {
            status_map.insert(
                path.to_owned(),
                st.chars().next().unwrap_or('M').to_string(),
            );
        }
    }

    let numstat_out = run_git(&repo_root, &["show", "--numstat", "--format=", sha])
        .await
        .unwrap_or_default();
    let mut files = Vec::new();
    for line in numstat_out.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let additions = parts[0].trim().parse::<u32>().unwrap_or(0);
        let deletions = parts[1].trim().parse::<u32>().unwrap_or(0);
        let path = parts[2].trim().to_owned();
        if is_repo_path_sensitive(&repo_root, data_dir, &path) {
            continue;
        }
        let status = status_map
            .get(&path)
            .cloned()
            .unwrap_or_else(|| "M".to_owned());
        files.push(GitFileChange {
            path,
            status,
            additions,
            deletions,
        });
    }

    let raw_diff = run_git(
        &repo_root,
        &[
            "show",
            "--format=",
            "--patch",
            "--no-ext-diff",
            "--no-textconv",
            sha,
        ],
    )
    .await
    .unwrap_or_default();
    let (diff, truncated) = truncate_diff(filter_sensitive_diff(&repo_root, data_dir, raw_diff));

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
