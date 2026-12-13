//! 本机 Git 只读查询实现：提供仓库根目录探测、提交图、未提交差异与提交详情查询。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::GitCommitDetail;
use tokio::process::Command;

use crate::workspace::git_graph;
use crate::workspace::traits::{GitGraphData, GitOps, WorkspaceError};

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
#[derive(Debug, Default, Clone)]
pub struct LocalGitOps {
    data_dir: Option<PathBuf>,
}

impl LocalGitOps {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dir: Some(data_dir),
        }
    }
}

#[async_trait]
impl GitOps for LocalGitOps {
    async fn repo_root(&self, dir: &Path) -> Result<Option<PathBuf>, WorkspaceError> {
        resolve_repo_root(dir).await
    }

    async fn git_graph(
        &self,
        dir: &Path,
        limit: u32,
        branch: Option<&str>,
        search: Option<&str>,
    ) -> Result<GitGraphData, WorkspaceError> {
        let data_dir = self.data_dir.as_deref().unwrap_or(Path::new(""));
        git_graph::load_git_graph(dir, data_dir, limit, branch, search).await
    }

    async fn git_diff(
        &self,
        dir: &Path,
        path: Option<&str>,
        staged: bool,
    ) -> Result<(String, bool), WorkspaceError> {
        let data_dir = self.data_dir.as_deref().unwrap_or(Path::new(""));
        git_graph::load_git_diff(dir, data_dir, path, staged).await
    }

    async fn git_commit_detail(
        &self,
        dir: &Path,
        sha: &str,
    ) -> Result<GitCommitDetail, WorkspaceError> {
        let data_dir = self.data_dir.as_deref().unwrap_or(Path::new(""));
        git_graph::load_git_commit_detail(dir, data_dir, sha).await
    }
}

struct GitOut {
    ok: bool,
    stdout: String,
    stderr: String,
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

/// 统一探测目录所在 Git 工作区根目录（单次 `rev-parse`，非工作树返回 `Ok(None)`）。
pub(super) async fn resolve_repo_root(dir: &Path) -> Result<Option<PathBuf>, WorkspaceError> {
    if !dir.is_dir() {
        return Ok(None);
    }
    let out = run_git(
        dir,
        &["rev-parse", "--is-inside-work-tree", "--show-toplevel"],
    )
    .await?;
    if !out.ok {
        return Ok(None);
    }
    Ok(parse_repo_root_output(&out.stdout))
}

pub(super) async fn run_git_stdout(dir: &Path, args: &[&str]) -> Result<String, WorkspaceError> {
    let out = run_git(dir, args).await?;
    if !out.ok {
        return Err(WorkspaceError::Git(out.message()));
    }
    Ok(out.stdout)
}

async fn run_git(dir: &Path, args: &[&str]) -> Result<GitOut, WorkspaceError> {
    let mut cmd = Command::new("git");
    for key in STRIPPED_GIT_ENV {
        cmd.env_remove(key);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("GCM_INTERACTIVE", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotepath=false",
            "-c",
            "diff.mnemonicPrefix=false",
            "-c",
            "diff.noprefix=false",
            "-c",
            if cfg!(windows) {
                "core.hooksPath=NUL"
            } else {
                "core.hooksPath=/dev/null"
            },
        ])
        .arg("-C")
        .arg(dir)
        .args(args)
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let child = cmd
        .spawn()
        .map_err(|err| WorkspaceError::Git(format!("启动 git 失败: {err}")))?;
    #[cfg(unix)]
    let pgid = child.id();

    match tokio::time::timeout(GIT_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(output)) => Ok(GitOut {
            ok: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }),
        Ok(Err(err)) => Err(WorkspaceError::Git(format!("执行 git 失败: {err}"))),
        Err(_) => {
            #[cfg(unix)]
            if let Some(pid) = pgid {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", "--", &format!("-{pid}")])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            Err(WorkspaceError::Git(format!("git {} 超时", args.join(" "))))
        }
    }
}

#[cfg(test)]
#[path = "git_tests.rs"]
mod tests;
