//! 历史提交区间与最近提交单文件 Diff 回退查询（支持重命名安全过滤与 Merge 第一父分支展开）。

use std::collections::HashSet;
use std::path::Path;

use mesh_protocol::GitDiffCommitRef;

use crate::workspace::git::{GitOut, run_git, run_single_file_full_diff};
use crate::workspace::git_diff_filter::{
    SingleFilePathspec, parse_name_status_z, resolve_single_file_pathspec, split_header_pair,
    unquote_git_path, with_repo_paths,
};
use crate::workspace::git_graph::{
    ensure_truncated_fallback_safe, load_commit_single_file_diff, push_single_file_args,
    resolve_commit_sha, validate_sha,
};
use crate::workspace::traits::WorkspaceError;

/// 按 Git C 风格转义含控制字符/引号/反斜杠的未跟踪文件路径（对齐 `core.quotepath=false`），
/// 保留合法 UTF-8 字符并使用 Git 标准转义 `\a`/`\b`/`\v`/`\f`，防止伪造 Diff 头或绕过重命名剥离。
pub(super) fn format_diff_b_path(rel: &str) -> String {
    if !rel
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b == b'"' || b == b'\\')
    {
        return format!("b/{rel}");
    }
    let mut out = String::with_capacity(rel.len() + 6);
    out.push_str("\"b/");
    for ch in rel.chars() {
        match ch {
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\x0b' => out.push_str("\\v"),
            '\x0c' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_ascii_control() => out.push_str(&format!("\\{:03o}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 收集暂存区中源路径敏感的重命名/拷贝目标，用于拦截全仓 Unstaged/Head/Auto 泄露密钥原文。
pub(in crate::workspace) async fn collect_tainted_staged_targets(
    repo_root: &Path,
    data_dir: &Path,
    staged_out: GitOut,
) -> Result<HashSet<String>, WorkspaceError> {
    if !staged_out.ok {
        return Err(WorkspaceError::Git(staged_out.message()));
    }
    let truncated = staged_out.truncated;
    let status = staged_out.stdout;
    with_repo_paths(repo_root, data_dir, move |paths| {
        if truncated && paths.overlaps_data_dir() {
            return Err(WorkspaceError::FileAccessDenied(
                "暂存变更过大且仓库与 Hub 数据目录重叠，无法核验重命名来源，已拒绝查看差异".into(),
            ));
        }
        let tainted = parse_name_status_z(&status)
            .into_iter()
            .filter(|e| e.old_path.is_some_and(|old| paths.sensitive(old)))
            .map(|e| e.path.to_owned())
            .collect();
        Ok(tainted)
    })
    .await?
}

fn header_token_matches_tainted(raw: &str, prefixed: bool, tainted: &HashSet<String>) -> bool {
    let Some(decoded) = unquote_git_path(raw) else {
        return true;
    };
    let rel = if prefixed {
        decoded
            .strip_prefix("a/")
            .or_else(|| decoded.strip_prefix("b/"))
            .unwrap_or(&decoded)
    } else {
        &decoded
    };
    tainted.contains(rel)
}

/// 从全仓 diff 输出中剔除触及敏感重命名目标的分段（按 Git C 风格反转义后精确比对，避免前缀误删与转义绕过）。
pub(in crate::workspace) fn strip_tainted_diff_sections(
    raw: String,
    tainted: &HashSet<String>,
) -> String {
    if tainted.is_empty() {
        return raw;
    }
    let is_tainted_section = |section: &str| {
        section
            .lines()
            .take_while(|l| !l.starts_with("@@") && *l != "GIT binary patch")
            .any(|line| {
                if let Some(rest) = line
                    .strip_prefix("diff --cc ")
                    .or_else(|| line.strip_prefix("diff --combined "))
                    .or_else(|| line.strip_prefix("rename to "))
                    .or_else(|| line.strip_prefix("copy to "))
                {
                    header_token_matches_tainted(rest, false, tainted)
                } else if let Some(rest) = line.strip_prefix("diff --git ") {
                    split_header_pair(rest).is_none_or(|splits| {
                        splits.into_iter().any(|(left, right)| {
                            header_token_matches_tainted(left, true, tainted)
                                || header_token_matches_tainted(right, true, tainted)
                        })
                    })
                } else if let Some(rest) = line
                    .strip_prefix("--- ")
                    .or_else(|| line.strip_prefix("+++ "))
                {
                    let clean = rest.split('\t').next().unwrap_or(rest);
                    header_token_matches_tainted(clean, true, tainted)
                } else if let Some(rest) = line.strip_prefix("Binary files ")
                    && let Some((left, right_all)) = rest.split_once(" and ")
                {
                    let right = right_all.strip_suffix(" differ").unwrap_or(right_all);
                    header_token_matches_tainted(left, true, tainted)
                        || header_token_matches_tainted(right, true, tainted)
                } else {
                    false
                }
            })
    };
    let mut out = String::with_capacity(raw.len());
    let mut section = String::new();
    let mut in_section = false;
    for line in raw.split_inclusive('\n') {
        let starts = line.starts_with("diff --git ")
            || line.starts_with("diff --cc ")
            || line.starts_with("diff --combined ");
        if starts {
            if in_section && !is_tainted_section(&section) {
                out.push_str(&section);
            }
            section.clear();
            in_section = true;
        }
        if in_section {
            section.push_str(line);
        }
    }
    if in_section && !is_tainted_section(&section) {
        out.push_str(&section);
    }
    out
}

async fn read_commit_meta(
    repo_root: &Path,
    sha: &str,
    base_sha: Option<&str>,
) -> Option<GitDiffCommitRef> {
    let commit_sha = resolve_commit_sha(repo_root, sha).await.ok()?;
    let out = run_git(
        repo_root,
        &["show", "-s", "--format=%H%n%h%n%s", &commit_sha, "--"],
    )
    .await
    .ok()?;
    if !out.ok {
        return None;
    }
    let fields: Vec<&str> = out.stdout.splitn(3, '\n').collect();
    if fields.len() < 3 {
        return None;
    }
    let full_sha = fields[0].trim().to_owned();
    let short_sha = fields[1].trim().to_owned();
    let message = fields[2].trim().to_owned();
    if full_sha.is_empty() {
        return None;
    }
    let (base_short_sha, commit_count) = match base_sha {
        Some(base) if base != full_sha => {
            let range = format!("{base}..{full_sha}");
            let count = run_git(repo_root, &["rev-list", "--count", &range])
                .await
                .ok()
                .filter(|r| r.ok)
                .and_then(|r| r.stdout.trim().parse::<u32>().ok())
                .unwrap_or(1)
                .max(1);
            let base_short = (count > 1).then(|| base.chars().take(7).collect::<String>());
            (base_short, count)
        }
        _ => (None, 1),
    };
    Some(GitDiffCommitRef {
        sha: full_sha,
        short_sha,
        message,
        base_short_sha,
        commit_count,
    })
}

pub(super) async fn load_turn_commit_diff(
    repo_root: &Path,
    data_dir: &Path,
    repo_rel: &str,
    base_sha: Option<&str>,
    head_sha: &str,
) -> Result<Option<(String, bool, GitDiffCommitRef)>, WorkspaceError> {
    let head = match validate_sha(head_sha) {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };
    let base = match base_sha.filter(|s| !s.trim().is_empty()) {
        Some(raw) => match validate_sha(raw) {
            Ok(s) if s != head => Some(s),
            _ => None,
        },
        None => None,
    };
    let Some(meta) = read_commit_meta(repo_root, head, base).await else {
        return Ok(None);
    };
    let Some(b) = base else {
        let diff_res = match load_commit_single_file_diff(
            repo_root,
            data_dir,
            head,
            vec![repo_rel.to_owned()],
        )
        .await
        {
            Ok(res) => res,
            Err(WorkspaceError::FileAccessDenied(msg)) => {
                return Err(WorkspaceError::FileAccessDenied(msg));
            }
            Err(WorkspaceError::Git(_)) => return Ok(None),
            Err(err) => return Err(err),
        };
        let Some((diff, truncated)) = diff_res else {
            return Ok(None);
        };
        return if !diff.trim().is_empty() || truncated {
            Ok(Some((diff, truncated, meta)))
        } else {
            Ok(None)
        };
    };
    // 过期或已改写的 base_sha 会导致 git diff 返回非零，此时静默返回 None 以回退到最近提交 Diff。
    let status_out = run_git(
        repo_root,
        &["diff", "-M", "--name-status", "-z", b, head, "--"],
    )
    .await?;
    if !status_out.ok {
        return Ok(None);
    }
    let parsed_spec = resolve_single_file_pathspec(
        repo_root,
        data_dir,
        status_out.stdout,
        vec![repo_rel.to_owned()],
    )
    .await?;
    let spec = if matches!(parsed_spec, SingleFilePathspec::Untouched) && status_out.truncated {
        ensure_truncated_fallback_safe(repo_root, data_dir, &[repo_rel.to_owned()]).await?;
        SingleFilePathspec::Single(repo_rel.to_owned())
    } else {
        parsed_spec
    };
    let mut args = vec![
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
    ];
    if !push_single_file_args(&mut args, &spec, &[b, head]) {
        return Ok(None);
    }
    let (diff, truncated) = match run_single_file_full_diff(repo_root, data_dir, &args).await {
        Ok(res) => res,
        Err(WorkspaceError::Git(_)) => return Ok(None),
        Err(err) => return Err(err),
    };
    if !diff.trim().is_empty() || truncated {
        return Ok(Some((diff, truncated, meta)));
    }
    Ok(None)
}

pub(super) async fn load_last_commit_diff(
    repo_root: &Path,
    data_dir: &Path,
    repo_rel: &str,
) -> Result<Option<(String, bool, GitDiffCommitRef)>, WorkspaceError> {
    let log_out = run_git(
        repo_root,
        &[
            "--literal-pathspecs",
            "log",
            "-m",
            "--first-parent",
            "-n",
            "1",
            "--format=%H%n%h%n%s",
            "--",
            repo_rel,
        ],
    )
    .await?;
    if !log_out.ok || log_out.stdout.trim().is_empty() {
        return Ok(None);
    }
    let fields: Vec<&str> = log_out.stdout.splitn(3, '\n').collect();
    if fields.len() < 3 {
        return Ok(None);
    }
    let sha = fields[0].trim().to_owned();
    let short_sha = fields[1].trim().to_owned();
    let message = fields[2].trim().to_owned();
    if sha.is_empty() {
        return Ok(None);
    }
    let Some((diff, truncated)) =
        load_commit_single_file_diff(repo_root, data_dir, &sha, vec![repo_rel.to_owned()]).await?
    else {
        return Ok(None);
    };
    Ok(Some((
        diff,
        truncated,
        GitDiffCommitRef {
            sha,
            short_sha,
            message,
            base_short_sha: None,
            commit_count: 1,
        },
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_diff_b_path_preserves_utf8_and_uses_git_control_escapes() {
        assert_eq!(format_diff_b_path("中\"文.txt"), "\"b/中\\\"文.txt\"");
        assert_eq!(
            format_diff_b_path("a\x07\x08\t\n\x0b\x0c\r\\b"),
            "\"b/a\\a\\b\\t\\n\\v\\f\\r\\\\b\""
        );
        assert_eq!(format_diff_b_path("plain.txt"), "b/plain.txt");
    }

    #[test]
    fn strip_tainted_handles_utf8_quotes_controls_and_exact_boundaries() {
        let mut tainted = HashSet::new();
        tainted.insert("中\"文.txt".to_owned());
        tainted.insert("ctrl\x07\x08\x0b\x0c.txt".to_owned());
        tainted.insert("foo".to_owned());

        let raw = concat!(
            "diff --git a/secrets/hub.key \"b/中\\\"文.txt\"\n",
            "rename from secrets/hub.key\n",
            "rename to \"中\\\"文.txt\"\n",
            "+++ \"b/中\\\"文.txt\"\n",
            "+HUB_SECRET=1\n",
            "diff --git \"a/ctrl\\a\\b\\v\\f.txt\" \"b/ctrl\\a\\b\\v\\f.txt\"\n",
            "+++ \"b/ctrl\\a\\b\\v\\f.txt\"\n",
            "+HUB_SECRET=2\n",
            "diff --git a/foo b/foo\n",
            "+++ b/foo\n",
            "+HUB_SECRET=3\n",
            "diff --git a/foobar.txt b/foobar.txt\n",
            "+++ b/foobar.txt\n",
            "+KEEP_ME=ok\n",
        )
        .to_owned();
        let out = strip_tainted_diff_sections(raw, &tainted);
        assert!(!out.contains("HUB_SECRET=1"));
        assert!(!out.contains("HUB_SECRET=2"));
        assert!(!out.contains("HUB_SECRET=3"));
        assert!(out.contains("KEEP_ME=ok"));
    }
}
