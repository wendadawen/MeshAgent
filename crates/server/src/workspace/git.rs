//! 本机 Git 只读查询实现：提供仓库根目录探测、提交图、未提交差异与提交详情查询。

use std::path::{Path, PathBuf};
use std::time::Duration;

use mesh_protocol::{FileLines, GitCommitDetail, GitCompare};

use crate::workspace::git_diff_filter::{filter_sensitive_diff, with_repo_paths};
use crate::workspace::traits::{GitDiffQuery, GitDiffResult, GitGraphData, WorkspaceError};
use crate::workspace::{git_compare, git_file_diff, git_graph};

#[path = "git_exec.rs"]
mod exec;
#[path = "git_listing.rs"]
mod listing;
pub(super) use listing::{list_paths, status};
#[path = "git_submodules.rs"]
mod submodules;
pub(super) use submodules::module_changes;

#[cfg(test)]
use exec::{
    ISOLATED_GIT_PREFIX, STDERR_LIMIT, STDOUT_LIMIT, STRIPPED_GIT_ENV, configure_isolated_git_env,
    is_git_config_kv_env, read_pipes,
};
use exec::{collect_repo_driver_disables, exec_isolated_git, inject_submodule_guard, stream_git};

const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// 基于本机 `git` CLI 的只读查询实现。
#[derive(Debug, Clone)]
pub struct LocalGitOps {
    data_dir: PathBuf,
}

impl LocalGitOps {
    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    pub async fn git_graph(
        &self,
        dir: &Path,
        limit: u32,
        branch: Option<&str>,
        search: Option<&str>,
        base_ref: Option<&str>,
    ) -> Result<GitGraphData, WorkspaceError> {
        git_graph::load_git_graph(dir, &self.data_dir, limit, branch, search, base_ref).await
    }

    pub async fn git_diff(
        &self,
        dir: &Path,
        query: GitDiffQuery<'_>,
    ) -> Result<GitDiffResult, WorkspaceError> {
        git_file_diff::load_git_diff(dir, &self.data_dir, query).await
    }

    /// 读取暂存区（`rev` 为空串）或某次提交里的文件，从 `start` 行起返回一段。
    pub async fn git_file_lines(
        &self,
        dir: &Path,
        path: &str,
        path_in_repo: bool,
        rev: &str,
        start: u64,
    ) -> Result<FileLines, WorkspaceError> {
        git_file_diff::load_version_lines(dir, &self.data_dir, path, path_in_repo, rev, start).await
    }

    pub async fn git_commit_detail(
        &self,
        dir: &Path,
        sha: &str,
        path: Option<&str>,
    ) -> Result<GitCommitDetail, WorkspaceError> {
        git_graph::load_git_commit_detail(dir, &self.data_dir, sha, path).await
    }

    pub async fn git_compare(
        &self,
        dir: &Path,
        base_ref: Option<&str>,
        path: Option<&str>,
        include_diff: bool,
    ) -> Result<GitCompare, WorkspaceError> {
        git_compare::load_git_compare(dir, &self.data_dir, base_ref, path, include_diff).await
    }
}

pub(super) struct GitOut {
    pub(super) truncated: bool,
    pub(super) ok: bool,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

impl GitOut {
    pub(super) fn message(&self) -> String {
        let err = self.stderr.trim();
        if !err.is_empty() {
            return err.to_owned();
        }
        self.stdout.trim().to_owned()
    }
}

/// 异步规范化仓库根与目标路径，返回 `(规范化仓库根, 相对仓库根的 `/` 路径)`。
pub(super) async fn repo_relative_prefix_async(
    repo_root: &Path,
    target: &Path,
) -> Option<(PathBuf, String)> {
    let canon_repo = tokio::fs::canonicalize(repo_root)
        .await
        .unwrap_or_else(|_| repo_root.to_path_buf());
    let canon_target = tokio::fs::canonicalize(target)
        .await
        .unwrap_or_else(|_| target.to_path_buf());
    let rel = canon_target
        .strip_prefix(&canon_repo)
        .ok()
        .and_then(crate::workspace::files::to_slash_path)?;
    Some((canon_repo, rel))
}

pub(super) fn parse_repo_root_output(stdout: &str) -> Option<PathBuf> {
    let (inside, rest) = stdout.split_once('\n')?;
    let inside = inside.trim();
    let no_lf = rest.strip_suffix('\n').unwrap_or(rest);
    let root = no_lf.strip_suffix('\r').unwrap_or(no_lf);
    (inside == "true" && !root.is_empty()).then(|| PathBuf::from(root))
}

/// 校验工作区路径的最近 `.git` 指针文件是否已损坏或悬空（指向不存在的 `gitdir:` 目标）。
/// 普通 `.git` 目录返回 `false`；损坏/悬空指针在 `resolve_repo_root` 与 `read_head_sha` 中静默降级为非仓库，
/// 避免在 `collect_repo_driver_disables` 阶段触发退出码 128。
fn has_broken_git_pointer(dir: &Path) -> bool {
    let Some(ancestor) = dir
        .ancestors()
        .find(|ancestor| std::fs::symlink_metadata(ancestor.join(".git")).is_ok())
    else {
        return false;
    };
    let git_entry = ancestor.join(".git");
    let Ok(meta) = std::fs::symlink_metadata(&git_entry) else {
        return false;
    };
    if meta.is_dir() {
        return false;
    }
    if meta.file_type().is_symlink() {
        return !std::fs::metadata(&git_entry).is_ok_and(|m| m.is_dir());
    }
    if !meta.is_file() {
        return true;
    }
    let Ok(raw) = std::fs::read_to_string(&git_entry) else {
        return true;
    };
    let Some(target) = raw
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return true;
    };
    let target_path = Path::new(target);
    let resolved = if target_path.is_absolute() {
        target_path.to_path_buf()
    } else {
        ancestor.join(target_path)
    };
    !resolved.is_dir()
}

/// 沿祖先目录快检 `.git` 标记（兼容普通仓库、worktree 与 submodule），非 Git 目录免派生子进程。
pub(crate) fn has_git_marker(dir: &Path) -> bool {
    dir.ancestors()
        .any(|ancestor| std::fs::symlink_metadata(ancestor.join(".git")).is_ok())
}

/// 按指定超时探测目录所在 Git 工作区根目录（单次 `rev-parse`，非工作树或损坏 `.git` 指针返回 `Ok(None)`）。
pub(super) async fn resolve_repo_root_with_timeout(
    dir: &Path,
    timeout: Duration,
) -> Result<Option<PathBuf>, WorkspaceError> {
    let path = dir.to_owned();
    let found = tokio::task::spawn_blocking(move || {
        if !path.is_dir() {
            return false;
        }
        let canon = std::fs::canonicalize(&path).unwrap_or(path);
        has_git_marker(&canon) && !has_broken_git_pointer(&canon)
    })
    .await
    .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    if !found {
        return Ok(None);
    }
    let out = run_git_io(
        dir,
        &["rev-parse", "--is-inside-work-tree", "--show-toplevel"],
        None,
        timeout,
    )
    .await?;
    if !out.ok {
        return Ok(None);
    }
    Ok(parse_repo_root_output(&out.stdout))
}

/// 只有 Git 明确报告尚无提交时，才以空树作为本轮起点。
pub(crate) async fn turn_base_sha(dir: &Path) -> Option<String> {
    if let Some(sha) = read_head_sha(dir).await {
        return Some(sha);
    }
    if !has_git_marker(dir) {
        return None;
    }
    let out = run_git_io(
        dir,
        &["status", "--porcelain=v2", "--branch", "-uno"],
        None,
        Duration::from_secs(2),
    )
    .await
    .ok()?;
    if !out.ok || !out.stdout.starts_with("# branch.oid (initial)\n") {
        return None;
    }
    Some(git_file_diff::empty_tree_hash(dir).await.into())
}

/// 快速只读探测目录当前 Git `HEAD` 提交完整哈希（非 Git 目录免起子进程，无首提交或异常静默返回 `None`）。
pub async fn read_head_sha(dir: &Path) -> Option<String> {
    let path = dir.to_owned();
    let found = tokio::task::spawn_blocking(move || {
        if !path.is_dir() {
            return false;
        }
        let canon = std::fs::canonicalize(&path).unwrap_or(path);
        has_git_marker(&canon) && !has_broken_git_pointer(&canon)
    })
    .await
    .ok()?;
    if !found {
        return None;
    }
    let out = run_git_io(
        dir,
        &["rev-parse", "--verify", "-q", "HEAD"],
        None,
        Duration::from_secs(2),
    )
    .await
    .ok()?;
    if !out.ok || out.truncated {
        return None;
    }
    let sha = out.stdout.trim();
    ((7..=64).contains(&sha.len()) && sha.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| sha.to_owned())
}

/// 统一探测目录所在 Git 工作区根目录（单次 `rev-parse`，非工作树返回 `Ok(None)`）。
pub(super) async fn resolve_repo_root(dir: &Path) -> Result<Option<PathBuf>, WorkspaceError> {
    resolve_repo_root_with_timeout(dir, GIT_TIMEOUT).await
}

pub(super) async fn run_git_stdout(dir: &Path, args: &[&str]) -> Result<String, WorkspaceError> {
    let (text, truncated) = run_git_bounded(dir, args).await?;
    if truncated {
        return Err(WorkspaceError::Git("Git 输出超过读取上限".into()));
    }
    Ok(text)
}

pub(super) async fn run_git_bounded(
    dir: &Path,
    args: &[&str],
) -> Result<(String, bool), WorkspaceError> {
    let out = run_git(dir, args).await?;
    if !out.ok {
        return Err(WorkspaceError::Git(out.message()));
    }
    Ok((out.stdout, out.truncated))
}

pub(super) async fn run_git_io(
    dir: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> Result<GitOut, WorkspaceError> {
    let driver_disables = collect_repo_driver_disables(dir, timeout).await?;
    let guarded_args = inject_submodule_guard(args);
    let label = format!("git {}", guarded_args.join(" "));
    let (out, err, truncated, status) = exec_isolated_git(
        dir,
        &driver_disables,
        &guarded_args,
        stdin_bytes,
        timeout,
        &label,
    )
    .await?;
    let ok = truncated || status.is_some_and(|s| s.success());
    // 路径输出不可用替代字符再次寻址：`-z` 列表按记录跳过无关非 UTF-8 项以免单文件击穿全仓查询。
    let stdout = if args.contains(&"-z") {
        // `-z` 列表被字节上限截断时先回退至上一个 `\0` 分隔符，避免截断在多字节 UTF-8 中间。
        let clean = if truncated {
            let end = out.iter().rposition(|&b| b == 0).map_or(0, |i| i + 1);
            &out[..end]
        } else {
            &out[..]
        };
        decode_nul_records(clean, args)
    } else if args.contains(&"--show-toplevel") {
        String::from_utf8(out).map_err(|_| WorkspaceError::Git("Git 路径不是 UTF-8".into()))?
    } else if args.first() == Some(&"branch") {
        decode_utf8_lines(&out)
    } else {
        String::from_utf8_lossy(&out).into_owned()
    };
    Ok(GitOut {
        ok,
        truncated,
        stdout,
        stderr: String::from_utf8_lossy(&err).into_owned(),
    })
}

/// 逐行解码 `git branch` 输出，跳过含非法 UTF-8 字节的单个分支记录，避免单条坏引用清零全部合法分支。
fn decode_utf8_lines(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(bytes.len());
    for line in bytes.split(|&b| b == b'\n') {
        if let Ok(s) = std::str::from_utf8(line)
            && !s.is_empty()
        {
            out.push_str(s);
            out.push('\n');
        }
    }
    out
}

/// 精确判定 `--numstat -z` 首段是否为重命名/拷贝头（恰含两处 `\t` 且第三字段为空：`<a>\t<b>\t`），
/// 避免把尾随 `\t` 的正常文件名（如 `1\t2\tfoo\t`）误判为重命名导致后续记录错位丢弃。
fn is_numstat_rename_header(record: &[u8]) -> bool {
    let mut tabs = record.splitn(3, |&b| b == b'\t');
    matches!(
        (tabs.next(), tabs.next(), tabs.next()),
        (Some(_), Some(_), Some(b""))
    )
}

/// 按 `-z` 格式边界解码 NUL 分隔输出，整条跳过含非法 UTF-8 字节的无关记录（保持 `R`/`C` 双路径配对同步）。
fn decode_nul_records(bytes: &[u8], args: &[&str]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    let is_porcelain = args
        .iter()
        .any(|&a| a == "--porcelain" || a.starts_with("--porcelain="));
    let is_name_status = args.contains(&"--name-status");
    let is_numstat = args.contains(&"--numstat");
    // 先剥离末尾单个 `\0` 再分片，避免截断或结尾分隔符产生伪空配对路径。
    let trimmed = bytes.strip_suffix(b"\0").unwrap_or(bytes);
    if trimmed.is_empty() {
        return String::new();
    }
    let mut parts = trimmed.split(|&b| b == 0);
    let mut out = String::with_capacity(bytes.len());
    let push_valid = |out: &mut String, items: &[&[u8]]| {
        let mut strs = Vec::with_capacity(items.len());
        for raw in items {
            let Ok(s) = std::str::from_utf8(raw) else {
                return;
            };
            strs.push(s);
        }
        for s in strs {
            out.push_str(s);
            out.push('\0');
        }
    };
    while let Some(first) = parts.next() {
        if first.is_empty() {
            continue;
        }
        if is_porcelain && first.len() >= 4 && first[2] == b' ' {
            if matches!(first[0], b'R' | b'C') || matches!(first[1], b'R' | b'C') {
                if let Some(orig) = parts.next()
                    && !orig.is_empty()
                {
                    push_valid(&mut out, &[first, orig]);
                }
            } else {
                push_valid(&mut out, &[first]);
            }
        } else if is_name_status {
            let Some(path) = parts.next() else { break };
            if matches!(first.first(), Some(b'R' | b'C')) {
                let Some(new_path) = parts.next() else { break };
                if !path.is_empty() && !new_path.is_empty() {
                    push_valid(&mut out, &[first, path, new_path]);
                }
            } else if !path.is_empty() {
                push_valid(&mut out, &[first, path]);
            }
        } else if is_numstat {
            if is_numstat_rename_header(first) {
                let (Some(old), Some(new)) = (parts.next(), parts.next()) else {
                    break;
                };
                if !old.is_empty() && !new.is_empty() {
                    push_valid(&mut out, &[first, old, new]);
                }
            } else {
                push_valid(&mut out, &[first]);
            }
        } else {
            push_valid(&mut out, &[first]);
        }
    }
    out
}

pub(super) async fn run_git(dir: &Path, args: &[&str]) -> Result<GitOut, WorkspaceError> {
    run_git_io(dir, args, None, GIT_TIMEOUT).await
}

/// 流式读取 `<rev>:<path>` 的文件内容。
pub(super) async fn read_blob_lines(
    repo_root: &Path,
    spec: &str,
    start: u64,
) -> Result<FileLines, WorkspaceError> {
    stream_git(
        repo_root,
        &["cat-file", "blob", spec],
        GIT_TIMEOUT,
        |stdout| crate::workspace::file_lines::read_lines(stdout, start),
    )
    .await
}

/// 单文件全上下文 Diff 最大体积（1 MiB，与代码文件预览上限对齐）；超限时自动回退标准上下文有界 Diff。
pub(super) const MAX_SINGLE_FILE_FULL_DIFF_BYTES: usize = 1024 * 1024;

/// 单文件全上下文 Diff：优先注入 `-U999999` 拉取整文件上下文（上限 1 MiB）；
/// 若文件过大超限，自动回退标准上下文 Diff，其余行由前端按行分段读取补齐。
pub(super) async fn run_single_file_full_diff(
    repo_root: &Path,
    data_dir: &Path,
    base_args: &[&str],
) -> Result<(String, bool), WorkspaceError> {
    let insert_at = base_args
        .iter()
        .position(|&a| a == "--no-textconv")
        .map(|i| i + 1)
        .or_else(|| base_args.iter().position(|&a| a == "--"))
        .unwrap_or(base_args.len());
    let mut full_args = Vec::with_capacity(base_args.len() + 1);
    full_args.extend_from_slice(&base_args[..insert_at]);
    full_args.push("-U999999");
    full_args.extend_from_slice(&base_args[insert_at..]);

    let full_out = run_git(repo_root, &full_args).await?;
    if !full_out.ok {
        return Err(WorkspaceError::Git(full_out.message()));
    }
    if !full_out.truncated && full_out.stdout.len() <= MAX_SINGLE_FILE_FULL_DIFF_BYTES {
        let raw = full_out.stdout;
        let diff = with_repo_paths(repo_root, data_dir, move |paths| {
            filter_sensitive_diff(paths, raw)
        })
        .await?;
        return Ok((diff, false));
    }
    let fallback_out = run_git(repo_root, base_args).await?;
    if !fallback_out.ok {
        return Err(WorkspaceError::Git(fallback_out.message()));
    }
    let raw = fallback_out.stdout;
    let mut diff = with_repo_paths(repo_root, data_dir, move |paths| {
        filter_sensitive_diff(paths, raw)
    })
    .await?;
    let (kept, cut) = crate::util::truncate_utf8_prefix(&diff, MAX_SINGLE_FILE_FULL_DIFF_BYTES);
    let kept = if cut {
        kept.rfind('\n').map_or(0, |i| i + 1)
    } else {
        kept.len()
    };
    diff.truncate(kept);
    Ok((diff, fallback_out.truncated || cut))
}

#[cfg(test)]
#[path = "git_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "git_security_tests.rs"]
mod security_tests;

#[cfg(test)]
mod edge_tests {
    use super::*;

    #[test]
    fn parse_repo_root_preserves_newlines_in_path() {
        assert_eq!(
            parse_repo_root_output("true\n/tmp/dir\nwith\nnewline\n"),
            Some(PathBuf::from("/tmp/dir\nwith\nnewline"))
        );
        assert_eq!(parse_repo_root_output("false\n/tmp/x\n"), None);
    }

    #[test]
    fn decode_utf8_lines_skips_invalid_branch_entry() {
        let raw = b"* main\n  \xff\xfe\n  feat/ok\n";
        assert_eq!(decode_utf8_lines(raw), "* main\n  feat/ok\n");
    }

    #[test]
    fn decode_nul_records_does_not_misparse_trailing_tab_filename_in_numstat() {
        let raw = b"1\t2\tfoo\t\x003\t4\tbar.rs\x001\t1\t\x00old.rs\x00new.rs\x00\xff\x00";
        let decoded = decode_nul_records(raw, &["show", "--numstat", "-z"]);
        assert_eq!(
            decoded,
            concat!(
                "1\t2\tfoo\t\0",
                "3\t4\tbar.rs\0",
                "1\t1\t\0old.rs\0new.rs\0"
            )
        );
    }

    #[test]
    fn decode_nul_records_drops_truncated_or_empty_paired_paths() {
        assert_eq!(
            decode_nul_records(
                b" M ok.rs\x00\xff\x00R  new.rs\x00",
                &["status", "--porcelain", "-z"]
            ),
            " M ok.rs\0"
        );
        assert_eq!(
            decode_nul_records(
                b" M ok.rs\x00\xff\x00R  new.rs\x00\x00",
                &["status", "--porcelain=v1", "-z"]
            ),
            " M ok.rs\0"
        );
        assert_eq!(
            decode_nul_records(
                b"R  new.rs\x00old.rs\x00R  \xff.rs\x00bad_old.rs\x00 M after.rs\x00",
                &["status", "--porcelain=v1", "-z"]
            ),
            "R  new.rs\0old.rs\0 M after.rs\0"
        );
        assert_eq!(
            decode_nul_records(
                b"M\x00a.rs\x00\xff\x00R100\x00old.rs\x00",
                &["show", "--name-status", "-z"]
            ),
            "M\0a.rs\0"
        );
        assert_eq!(
            decode_nul_records(
                b"1\t1\t\x00old.rs\x00new.rs\x00\xff\x001\t1\t\x00half.rs\x00",
                &["show", "--numstat", "-z"]
            ),
            "1\t1\t\0old.rs\0new.rs\0"
        );
    }

    #[tokio::test]
    async fn broken_git_pointer_file_degrades_to_none_instead_of_exit_128() {
        let tmp = crate::workspace::test_support::TestDir::new("git-broken-ptr");
        std::fs::write(tmp.join(".git"), "gitdir: /nonexistent/path/to/gitdir\n").unwrap();
        assert_eq!(resolve_repo_root(tmp.path()).await.unwrap(), None);
        assert_eq!(read_head_sha(tmp.path()).await, None);
    }
}
