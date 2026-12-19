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

/// 需要清理的 Git 仓库与外部命令覆写环境变量，防止宿主机环境劫持 `-C <dir>` 目标仓库或绕过 `-c` 禁用项。
const STRIPPED_GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_PREFIX",
    "GIT_EXTERNAL_DIFF",
    "GIT_PAGER",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
];

fn is_git_config_kv_env(name: &str) -> bool {
    ["GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_"]
        .iter()
        .any(|prefix| {
            name.get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        })
}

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

fn configure_isolated_git_env(cmd: &mut Command) {
    for key in STRIPPED_GIT_ENV {
        cmd.env_remove(key);
    }
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(is_git_config_kv_env) {
            cmd.env_remove(&key);
        }
    }
    let null_dev = null_device();
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_dev)
        .env("LC_ALL", "C");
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

fn parse_driver_disables(raw: &[u8]) -> Result<Vec<String>, WorkspaceError> {
    let mut seen = std::collections::HashSet::new();
    let mut args = Vec::new();
    for record in raw.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let key_bytes = record.split(|&b| b == b'\n').next().unwrap_or(record);
        let key = std::str::from_utf8(key_bytes).map_err(|_| {
            WorkspaceError::Git("仓库包含非 UTF-8 的 Git 驱动配置，已拒绝执行".into())
        })?;
        if let Some(rest) = key.strip_prefix("filter.") {
            if let Some((sub, _)) = rest.rsplit_once('.')
                && !sub.is_empty()
            {
                if sub.contains(['=', '\n', '\r', '\0']) {
                    return Err(WorkspaceError::Git(
                        "仓库包含无法安全禁用的 Git filter 驱动名，已拒绝执行".into(),
                    ));
                }
                push_filter_disables(sub, &mut seen, &mut args);
            }
        } else if let Some(rest) = key.strip_prefix("diff.")
            && let Some((sub, _)) = rest.rsplit_once('.')
            && !sub.is_empty()
        {
            if sub.contains(['=', '\n', '\r', '\0']) {
                return Err(WorkspaceError::Git(
                    "仓库包含无法安全禁用的 Git diff 驱动名，已拒绝执行".into(),
                ));
            }
            push_diff_disables(sub, &mut seen, &mut args);
        }
    }
    Ok(args)
}

/// 由 `git config` 作为单一真源在只读隔离环境下枚举仓库生效的全部 `filter.*`/`diff.*` 驱动并置空禁用；
/// 任何配置损坏、超限、超时或异常退出一律 fail-closed，拒绝执行后续 `git` 命令。
async fn collect_repo_driver_disables(
    dir: &Path,
    timeout: Duration,
) -> Result<Vec<String>, WorkspaceError> {
    let mut cmd = Command::new("git");
    configure_isolated_git_env(&mut cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args([
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.pager=cat",
            "-C",
        ])
        .arg(dir)
        .args([
            "config",
            "--includes",
            "--null",
            "--get-regexp",
            r"^(filter|diff)\.",
        ])
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|err| WorkspaceError::Git(format!("启动 git config 失败: {err}")))?;
    let result = tokio::time::timeout(timeout, async {
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("缺少标准输出管道"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| std::io::Error::other("缺少错误输出管道"))?;
        let (out, err, truncated) = read_pipes(stdout, stderr).await?;
        let status = if truncated {
            None
        } else {
            Some(child.wait().await?)
        };
        Ok::<_, std::io::Error>((out, err, truncated, status))
    })
    .await;
    if !matches!(result, Ok(Ok((_, _, false, Some(_))))) {
        mesh_execution::terminate(&mut child).await;
    }
    let (out, err, truncated, status) = result
        .map_err(|_| WorkspaceError::Git("探测仓库 Git 驱动配置超时".into()))?
        .map_err(|err| WorkspaceError::Git(format!("探测仓库 Git 驱动配置失败: {err}")))?;
    if truncated {
        return Err(WorkspaceError::Git(
            "仓库 Git 驱动配置输出超过安全上限，已拒绝执行".into(),
        ));
    }
    match status.and_then(|s| s.code()) {
        Some(0) => parse_driver_disables(&out),
        Some(1) if out.is_empty() && err.iter().all(u8::is_ascii_whitespace) => Ok(Vec::new()),
        code => {
            let detail = String::from_utf8_lossy(&err).trim().to_owned();
            let reason = if detail.is_empty() {
                format!("退出码 {code:?}")
            } else {
                detail
            };
            Err(WorkspaceError::Git(format!(
                "仓库 Git 配置安全检查失败（已拒绝执行）: {reason}"
            )))
        }
    }
}

pub(super) async fn run_git_io(
    dir: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> Result<GitOut, WorkspaceError> {
    let driver_disables = collect_repo_driver_disables(dir, timeout).await?;
    let mut cmd = Command::new("git");
    configure_isolated_git_env(&mut cmd);
    let null_dev = null_device();
    cmd.stdin(if stdin_bytes.is_some() {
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
