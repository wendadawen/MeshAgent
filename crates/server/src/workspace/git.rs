//! 本机 Git 只读查询实现：提供仓库根目录探测、提交图、未提交差异与提交详情查询。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{GitBranchDiff, GitCommitDetail, WorktreeInfo};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::workspace::traits::{GitGraphData, GitOps, WorkspaceError};
use crate::workspace::{git_branch_diff, git_graph, worktree};

const STDOUT_LIMIT: usize = 2 * 1024 * 1024;
const STDERR_LIMIT: usize = 64 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// 需要清理的 Git 仓库覆写环境变量，防止宿主机环境劫持 `-C <dir>` 目标仓库。
const STRIPPED_GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_PREFIX",
];

/// 基于本机 `git` CLI 的只读查询实现。
#[derive(Debug, Clone)]
pub struct LocalGitOps {
    data_dir: PathBuf,
}

impl LocalGitOps {
    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }
}

#[async_trait]
impl GitOps for LocalGitOps {
    async fn git_graph(
        &self,
        dir: &Path,
        limit: u32,
        branch: Option<&str>,
        search: Option<&str>,
    ) -> Result<GitGraphData, WorkspaceError> {
        git_graph::load_git_graph(dir, &self.data_dir, limit, branch, search).await
    }

    async fn git_diff(
        &self,
        dir: &Path,
        path: Option<&str>,
        staged: bool,
        ignore_whitespace: bool,
    ) -> Result<(String, bool), WorkspaceError> {
        git_graph::load_git_diff(dir, &self.data_dir, path, staged, ignore_whitespace).await
    }

    async fn git_commit_detail(
        &self,
        dir: &Path,
        sha: &str,
        path: Option<&str>,
        ignore_whitespace: bool,
    ) -> Result<GitCommitDetail, WorkspaceError> {
        git_graph::load_git_commit_detail(dir, &self.data_dir, sha, path, ignore_whitespace).await
    }

    async fn git_branch_diff(
        &self,
        dir: &Path,
        base_ref: Option<&str>,
        path: Option<&str>,
        ignore_whitespace: bool,
    ) -> Result<GitBranchDiff, WorkspaceError> {
        git_branch_diff::load_git_branch_diff(
            dir,
            &self.data_dir,
            base_ref,
            path,
            ignore_whitespace,
        )
        .await
    }

    async fn list_worktrees(
        &self,
        dir: &Path,
        active_session_cwds: &[String],
    ) -> Result<Vec<WorktreeInfo>, WorkspaceError> {
        worktree::list_worktrees(dir, active_session_cwds).await
    }

    async fn create_worktree(
        &self,
        dir: &Path,
        branch_name: Option<&str>,
        base_ref: Option<&str>,
    ) -> Result<WorktreeInfo, WorkspaceError> {
        worktree::create_worktree(dir, branch_name, base_ref).await
    }

    async fn remove_worktree(
        &self,
        dir: &Path,
        path: &str,
        active_session_cwds: &[String],
    ) -> Result<(bool, Option<String>), WorkspaceError> {
        worktree::remove_worktree(dir, path, active_session_cwds).await
    }

    async fn prune_worktrees(
        &self,
        dir: &Path,
        active_session_cwds: &[String],
    ) -> Result<(Vec<String>, Vec<String>), WorkspaceError> {
        worktree::prune_worktrees(dir, active_session_cwds).await
    }
}

pub(super) struct GitOut {
    pub(super) truncated: bool,
    pub(super) ok: bool,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

impl GitOut {
    fn message(&self) -> String {
        let err = self.stderr.trim();
        if !err.is_empty() {
            return err.to_owned();
        }
        self.stdout.trim().to_owned()
    }
}

pub(super) fn parse_repo_root_output(stdout: &str) -> Option<PathBuf> {
    let mut lines = stdout.lines();
    let inside = lines.next().map(str::trim)?;
    let root = lines.next()?.trim_end_matches('\r');
    (inside == "true" && !root.is_empty()).then(|| PathBuf::from(root))
}

/// 沿祖先目录快检 `.git` 标记（兼容普通仓库、worktree 与 submodule），非 Git 目录免派生子进程。
fn has_git_marker(dir: &Path) -> bool {
    dir.ancestors()
        .any(|ancestor| std::fs::symlink_metadata(ancestor.join(".git")).is_ok())
}

/// 按指定超时探测目录所在 Git 工作区根目录（单次 `rev-parse`，非工作树返回 `Ok(None)`）。
pub(super) async fn resolve_repo_root_with_timeout(
    dir: &Path,
    timeout: Duration,
) -> Result<Option<PathBuf>, WorkspaceError> {
    let path = dir.to_owned();
    let found = tokio::task::spawn_blocking(move || {
        path.is_dir() && has_git_marker(&std::fs::canonicalize(&path).unwrap_or(path))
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

// 各管道额外探测一字节；只有确实超限才提前回收，不把恰好达到上限的输出误判为截断。
async fn read_pipes(
    mut stdout: impl AsyncRead + Unpin,
    mut stderr: impl AsyncRead + Unpin,
) -> std::io::Result<(Vec<u8>, Vec<u8>, bool)> {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let (mut out_buf, mut err_buf) = ([0; 8192], [0; 4096]);
    let (mut out_done, mut err_done) = (false, false);
    while !out_done || !err_done {
        let out_cap = out_buf.len().min(STDOUT_LIMIT + 1 - out.len());
        let err_cap = err_buf.len().min(STDERR_LIMIT + 1 - err.len());
        tokio::select! {
            n = stdout.read(&mut out_buf[..out_cap]), if !out_done => {
                let n = n?;
                out_done = n == 0;
                out.extend_from_slice(&out_buf[..n]);
            }
            n = stderr.read(&mut err_buf[..err_cap]), if !err_done => {
                let n = n?;
                err_done = n == 0;
                err.extend_from_slice(&err_buf[..n]);
            }
        }
        if err.len() > STDERR_LIMIT {
            return Err(std::io::Error::other("Git 标准错误输出超过读取上限"));
        }
        if out.len() > STDOUT_LIMIT {
            out.truncate(STDOUT_LIMIT);
            return Ok((out, err, true));
        }
    }
    Ok((out, err, false))
}

fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

fn read_regular_text(path: &Path, max_bytes: u64) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
}

fn parse_git_config_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"') {
        let mut out = String::new();
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                break;
            } else {
                out.push(ch);
            }
        }
        return out.trim().to_owned();
    }
    let end = trimmed.find(['#', ';']).unwrap_or(trimmed.len());
    trimmed[..end].trim().to_owned()
}

fn push_filter_disables(
    sub: &str,
    seen: &mut std::collections::HashSet<String>,
    args: &mut Vec<String>,
) {
    if !seen.insert(format!("filter:{sub}")) {
        return;
    }
    for key in ["clean", "smudge", "process"] {
        args.push("-c".to_owned());
        args.push(format!("filter.{sub}.{key}="));
    }
    args.push("-c".to_owned());
    args.push(format!("filter.{sub}.required=false"));
}

fn push_diff_disables(
    sub: &str,
    seen: &mut std::collections::HashSet<String>,
    args: &mut Vec<String>,
) {
    if !seen.insert(format!("diff:{sub}")) {
        return;
    }
    for key in ["textconv", "command"] {
        args.push("-c".to_owned());
        args.push(format!("diff.{sub}.{key}="));
    }
}

/// 递归扫描仓库本地 `.git/config`、`commondir` 及 `[include]`/`[includeIf]` 引入的配置文件，
/// 收集全部 `[filter "<name>"]` 与 `[diff "<name>"]` 驱动名并通过 `-c` 显式置空，阻断恶意仓库外部命令执行。
fn collect_repo_driver_disables(dir: &Path) -> Vec<String> {
    use std::collections::{HashSet, VecDeque};
    const MAX_CONFIG_BYTES: u64 = 256 * 1024;
    const MAX_POINTER_BYTES: u64 = 4096;
    const MAX_INCLUDE_DEPTH: usize = 8;
    const MAX_CONFIG_FILES: usize = 64;

    let mut git_dir = None;
    let mut cur = Some(dir);
    while let Some(d) = cur {
        let dot_git = d.join(".git");
        if let Ok(meta) = std::fs::symlink_metadata(&dot_git) {
            if !meta.file_type().is_symlink() && meta.is_dir() {
                git_dir = Some(dot_git);
                break;
            }
            if let Some(text) = read_regular_text(&dot_git, MAX_POINTER_BYTES)
                && let Some(raw) = text.trim().strip_prefix("gitdir:")
            {
                let p = PathBuf::from(raw.trim());
                let resolved = if p.is_absolute() { p } else { d.join(p) };
                if is_real_dir(&resolved) {
                    git_dir = Some(resolved);
                }
                break;
            }
        }
        cur = d.parent();
    }
    let Some(gdir) = git_dir else {
        return Vec::new();
    };
    let mut queue = VecDeque::from([(gdir.join("config"), 0usize)]);
    if let Some(cd_raw) = read_regular_text(&gdir.join("commondir"), MAX_POINTER_BYTES) {
        let trimmed = cd_raw.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            let common = if p.is_absolute() { p } else { gdir.join(p) };
            if is_real_dir(&common) {
                queue.push_back((common.join("config"), 0));
            }
        }
    }

    let mut visited = HashSet::new();
    let mut seen_drivers = HashSet::new();
    let mut args = Vec::new();
    while let Some((cfg, depth)) = queue.pop_front() {
        if visited.len() >= MAX_CONFIG_FILES {
            break;
        }
        let key = std::fs::canonicalize(&cfg).unwrap_or_else(|_| cfg.clone());
        if !visited.insert(key) {
            continue;
        }
        let Some(content) = read_regular_text(&cfg, MAX_CONFIG_BYTES) else {
            continue;
        };
        let mut cur_section = String::new();
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix('[')
                && let Some(close_idx) = rest.find(']')
            {
                let inner = &rest[..close_idx];
                let mut parts = inner.splitn(2, char::is_whitespace);
                let section = parts.next().unwrap_or("").trim().to_ascii_lowercase();
                let sub = parts.next().unwrap_or("").trim().trim_matches('"').trim();
                cur_section = section.clone();
                if sub.is_empty() || sub.contains('\n') || sub.contains('\r') || sub.contains('=') {
                    continue;
                }
                if section == "filter" {
                    push_filter_disables(sub, &mut seen_drivers, &mut args);
                } else if section == "diff" {
                    push_diff_disables(sub, &mut seen_drivers, &mut args);
                }
                continue;
            }
            if depth < MAX_INCLUDE_DEPTH
                && matches!(cur_section.as_str(), "include" | "includeif")
                && let Some((k, v)) = trimmed.split_once('=')
                && k.trim().eq_ignore_ascii_case("path")
            {
                let inc_val = parse_git_config_value(v);
                if inc_val.is_empty() {
                    continue;
                }
                let p = PathBuf::from(&inc_val);
                let resolved = if p.is_absolute() {
                    p
                } else if let Some(parent) = cfg.parent() {
                    parent.join(p)
                } else {
                    continue;
                };
                queue.push_back((resolved, depth + 1));
            }
        }
    }
    args
}

pub(super) async fn run_git_io(
    dir: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> Result<GitOut, WorkspaceError> {
    let driver_disables = collect_repo_driver_disables(dir);
    let mut cmd = Command::new("git");
    for key in STRIPPED_GIT_ENV {
        cmd.env_remove(key);
    }
    let null_dev = null_device();
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_dev)
        .env("LC_ALL", "C")
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args([
            "-c",
            "core.pager=cat",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotepath=false",
            "-c",
            "diff.mnemonicPrefix=false",
            "-c",
            "diff.noprefix=false",
            "-c",
            "diff.external=",
            "-c",
            "core.sshCommand=false",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "filter.lfs.clean=",
            "-c",
            "filter.lfs.smudge=",
            "-c",
            "filter.lfs.process=",
            "-c",
            &format!("core.attributesFile={null_dev}"),
            "-c",
            &format!("core.hooksPath={null_dev}"),
        ])
        .args(&driver_disables)
        .arg("-C")
        .arg(dir)
        .args(args)
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|err| WorkspaceError::Git(format!("启动 git 失败: {err}")))?;
    let result = tokio::time::timeout(timeout, async {
        let mut stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("缺少标准输出管道"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| std::io::Error::other("缺少错误输出管道"))?;
        let write_fut = async {
            if let (Some(bytes), Some(mut pipe)) = (stdin_bytes, stdin.take()) {
                let _ = pipe.write_all(bytes).await;
                let _ = pipe.shutdown().await;
            }
        };
        let read = read_pipes(stdout, stderr);
        tokio::pin!(read);
        let (out, err, truncated) = tokio::select! {
            result = &mut read => result?,
            () = write_fut => read.await?,
        };
        // 先读管道后 wait，截断时保留 Child 的组长编号以便整组回收。
        let ok = truncated || child.wait().await?.success();
        Ok::<_, std::io::Error>((out, err, truncated, ok))
    })
    .await;
    if !matches!(result, Ok(Ok((_, _, false, _)))) {
        mesh_execution::terminate(&mut child).await;
    }
    let (out, err, truncated, ok) = result
        .map_err(|_| WorkspaceError::Git(format!("git {} 超时", args.join(" "))))?
        .map_err(|err| WorkspaceError::Git(format!("执行 git 失败: {err}")))?;
    // 路径输出不可用替代字符再次寻址；正文则允许展示非 UTF-8 文本的可读部分。
    let stdout = if args.contains(&"-z")
        || args.contains(&"--show-toplevel")
        || args.first() == Some(&"branch")
    {
        // `-z` 列表被字节上限截断时先回退至上一个 `\0` 分隔符，避免截断在多字节 UTF-8 中间报错。
        let clean = if truncated && args.contains(&"-z") {
            let end = out.iter().rposition(|&b| b == 0).map_or(0, |i| i + 1);
            &out[..end]
        } else {
            &out[..]
        };
        String::from_utf8(clean.to_vec())
            .map_err(|_| WorkspaceError::Git("Git 路径不是 UTF-8".into()))?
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

async fn run_git(dir: &Path, args: &[&str]) -> Result<GitOut, WorkspaceError> {
    run_git_io(dir, args, None, GIT_TIMEOUT).await
}

#[cfg(test)]
#[path = "git_tests.rs"]
mod tests;

#[cfg(test)]
mod fast_probe_tests {
    use super::*;

    #[tokio::test]
    async fn fast_git_marker_handles_non_git_and_gitfile_submodule() -> Result<(), WorkspaceError> {
        let base = std::env::temp_dir().join(format!("mesh-git-probe-{}", uuid::Uuid::new_v4()));
        let non_git = base.join("plain/nested");
        let submod_src = base.join("submod/src");
        tokio::fs::create_dir_all(&non_git)
            .await
            .map_err(|e| WorkspaceError::Io(e.to_string()))?;
        tokio::fs::create_dir_all(&submod_src)
            .await
            .map_err(|e| WorkspaceError::Io(e.to_string()))?;
        // 模拟 worktree / submodule 的 `.git` 指针文件
        tokio::fs::write(base.join("submod/.git"), "gitdir: ../.git/modules/submod\n")
            .await
            .map_err(|e| WorkspaceError::Io(e.to_string()))?;

        if !has_git_marker(&std::env::temp_dir()) {
            assert!(!has_git_marker(&non_git));
        }
        assert!(has_git_marker(&base.join("submod")));
        assert!(has_git_marker(&submod_src));
        assert_eq!(
            resolve_repo_root_with_timeout(&non_git, Duration::from_secs(5)).await?,
            None
        );

        let _ = tokio::fs::remove_dir_all(&base).await;
        Ok(())
    }
}
