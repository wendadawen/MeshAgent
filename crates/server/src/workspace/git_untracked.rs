//! 未跟踪文件的收集与有界补丁。
use super::*;
use crate::workspace::file_content::decode_text_preview;
use crate::workspace::git_graph::MAX_DIFF_BYTES;
use std::io::Read;
pub(in crate::workspace) async fn collect_untracked_paths(
    repo_root: &Path,
    data_dir: &Path,
) -> Result<(Vec<String>, bool), WorkspaceError> {
    let out = run_git(
        repo_root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )
    .await?;
    if !out.ok {
        return Err(WorkspaceError::Git(out.message()));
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

/// 按 `max_bytes` 预算构建未跟踪文本文件的合成 Diff：先按预算写入正文并统计实际行数，
/// 再拼装 `@@ -0,0 +1,<written_lines> @@` hunk 头，确保声明行数与实际正文严格一致。
pub(super) fn format_untracked_synthetic_diff(
    repo_rel: &str,
    text: &str,
    max_bytes: usize,
) -> (String, bool) {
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

pub(in crate::workspace) async fn build_untracked_preview(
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
        {
            return (String::new(), true);
        }
        let (text, cut, binary) = decode_text_preview(bytes, max_bytes, 0);
        if binary {
            return (String::new(), true);
        }
        let (diff, capped) = format_untracked_synthetic_diff(&p, &text, max_bytes);
        if diff.len() > max_bytes {
            return (String::new(), true);
        }
        (diff, cut || capped)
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

pub(in crate::workspace) async fn append_untracked(
    repo_root: &Path,
    data_dir: &Path,
    mut diff: String,
    mut truncated: bool,
    untracked: &[String],
) -> Result<(String, bool), WorkspaceError> {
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
