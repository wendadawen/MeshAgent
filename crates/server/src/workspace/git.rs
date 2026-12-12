//! 本机 Git worktree 隔离实现：为子会话提供独立副本、改动摘要、安全合并与归档清理。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::GitCommitDetail;
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::workspace::git_graph;
use crate::workspace::traits::{
    GitGraphData, GitOps, WorkspaceError, WorktreeHandle, WorktreeSummary,
};

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const DIFF_STAT_GUARD_CHARS: usize = 16_000;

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

/// 基于本机 `git` CLI 的 worktree 实现（内置按仓库根串行化的异步写锁，防止并发合并/清理踩踏 `.git/index.lock`）。
#[derive(Debug, Default, Clone)]
pub struct LocalGitOps {
    repo_locks: Arc<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>>,
    data_dir: Option<PathBuf>,
}

impl LocalGitOps {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        Self {
            repo_locks: Arc::new(Mutex::new(HashMap::new())),
            data_dir: Some(data_dir),
        }
    }

    async fn lock_repo(&self, repo_root: &Path) -> Arc<Mutex<()>> {
        let key = tokio::fs::canonicalize(repo_root)
            .await
            .unwrap_or_else(|_| repo_root.to_path_buf());
        let mut map = self.repo_locks.lock().await;
        Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
    }

    async fn remove_worktree_locked(
        &self,
        repo_root: &Path,
        worktree_dir: &Path,
        branch: &str,
        delete_branch: bool,
    ) -> Result<(), WorkspaceError> {
        if !branch.trim().is_empty() {
            validate_branch_name(branch)?;
        }
        if same_path(repo_root, worktree_dir).await {
            return Err(WorkspaceError::InvalidPath(
                "拒绝清理主仓库根目录本身".into(),
            ));
        }

        let meta = match tokio::fs::symlink_metadata(worktree_dir).await {
            Ok(meta) => Some(meta),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(WorkspaceError::Io(format!("检查 worktree 失败: {e}"))),
        };
        if meta.as_ref().is_some_and(|m| m.file_type().is_symlink()) {
            tokio::fs::remove_file(worktree_dir)
                .await
                .map_err(|err| WorkspaceError::Io(format!("移除异常符号链接失败: {err}")))?;
        } else if meta.is_some_and(|m| m.is_dir()) {
            // 归档保留分支场景：若工作区有未提交改动，先自动提交快照到子分支再清目录，确保不丢代码。
            if !delete_branch && !branch.trim().is_empty() {
                auto_commit_dirty(
                    worktree_dir,
                    &format!("meshagent: archive snapshot {branch}"),
                )
                .await?;
            }
            let dir_str = worktree_dir.to_string_lossy().into_owned();
            // 只有明确丢弃或合并后才允许强制清理。归档时 Git 拒绝删除就保留现场。
            let mut args = vec!["worktree", "remove"];
            if delete_branch {
                args.extend(["--force", "--force"]);
            }
            args.extend(["--", &dir_str]);
            let removed = run_git(repo_root, &args).await?;
            if !removed.ok {
                return Err(WorkspaceError::Git(format!(
                    "清理 worktree 失败: {}",
                    removed.message()
                )));
            }
        }

        let _ = run_git(repo_root, &["worktree", "prune"]).await;
        if tokio::fs::symlink_metadata(worktree_dir).await.is_ok() {
            return Err(WorkspaceError::Io(format!(
                "worktree 目录清理后仍存在: {}",
                worktree_dir.display()
            )));
        }
        if delete_branch && !branch.trim().is_empty() {
            let exists = run_git(
                repo_root,
                &[
                    "show-ref",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{branch}"),
                ],
            )
            .await?;
            if exists.ok {
                let del = run_git(repo_root, &["branch", "-D", "--", branch]).await?;
                if !del.ok {
                    return Err(WorkspaceError::Git(format!(
                        "删除子分支 {branch} 失败: {}",
                        del.message()
                    )));
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl GitOps for LocalGitOps {
    async fn repo_root(&self, dir: &Path) -> Result<Option<PathBuf>, WorkspaceError> {
        if !dir.is_dir() {
            return Ok(None);
        }
        let inside = run_git(dir, &["rev-parse", "--is-inside-work-tree"]).await?;
        if !inside.ok || inside.stdout.trim() != "true" {
            return Ok(None);
        }
        let out = run_git(dir, &["rev-parse", "--show-toplevel"]).await?;
        if !out.ok {
            return Ok(None);
        }
        let trimmed = out.stdout.trim();
        Ok((!trimmed.is_empty()).then(|| PathBuf::from(trimmed)))
    }

    async fn create_worktree(
        &self,
        repo_root: &Path,
        worktree_dir: &Path,
        branch: &str,
    ) -> Result<WorktreeHandle, WorkspaceError> {
        validate_branch_name(branch)?;
        let repo_lock = self.lock_repo(repo_root).await;
        let _guard = repo_lock.lock().await;

        let head = run_git(repo_root, &["rev-parse", "--verify", "HEAD"]).await?;
        if !head.ok {
            return Err(WorkspaceError::Git(
                "Git 仓库尚无任何提交，无法创建隔离 worktree".into(),
            ));
        }
        let base_branch = current_branch(repo_root)
            .await
            .unwrap_or_else(|| "HEAD".into());
        if let Some(parent) = worktree_dir.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|err| WorkspaceError::Io(err.to_string()))?;
        }
        if tokio::fs::symlink_metadata(worktree_dir).await.is_ok() {
            self.remove_worktree_locked(repo_root, worktree_dir, branch, false)
                .await?;
        }
        let dir_str = worktree_dir.to_string_lossy().into_owned();
        let added = run_git(
            repo_root,
            &["worktree", "add", "-b", branch, "--", &dir_str, "HEAD"],
        )
        .await?;
        if !added.ok {
            return Err(WorkspaceError::Git(format!(
                "创建 worktree 失败: {}",
                added.message()
            )));
        }
        Ok(WorktreeHandle {
            repo_root: repo_root.to_path_buf(),
            worktree_dir: worktree_dir.to_path_buf(),
            branch: branch.to_owned(),
            base_branch,
        })
    }

    async fn summarize_worktree(
        &self,
        repo_root: &Path,
        worktree_dir: &Path,
        branch: &str,
    ) -> Result<WorktreeSummary, WorkspaceError> {
        validate_branch_name(branch)?;
        let base_branch = current_branch(repo_root)
            .await
            .unwrap_or_else(|| "HEAD".into());
        let dirty_files = if worktree_dir.is_dir() {
            let status = run_git(worktree_dir, &["status", "--porcelain"]).await?;
            if !status.ok {
                return Err(WorkspaceError::Git(format!(
                    "读取 worktree 状态失败: {}",
                    status.message()
                )));
            }
            status
                .stdout
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        } else {
            Vec::new()
        };
        let ahead_out = run_git(
            repo_root,
            &["rev-list", "--count", &format!("HEAD..{branch}"), "--"],
        )
        .await?;
        let commits_ahead = if ahead_out.ok {
            ahead_out.stdout.trim().parse::<u32>().unwrap_or(0)
        } else {
            0
        };
        let mut stats = Vec::new();
        let branch_stat = run_git(
            repo_root,
            &["diff", "--stat", &format!("HEAD...{branch}"), "--"],
        )
        .await?;
        if branch_stat.ok && !branch_stat.stdout.trim().is_empty() {
            stats.push(format!("已提交改动:\n{}", branch_stat.stdout.trim()));
        }
        if worktree_dir.is_dir() {
            let wt_stat = run_git(worktree_dir, &["diff", "--stat", "HEAD", "--"]).await?;
            if wt_stat.ok && !wt_stat.stdout.trim().is_empty() {
                stats.push(format!("未提交改动:\n{}", wt_stat.stdout.trim()));
            }
        }
        let combined = stats.join("\n\n");
        let diff_stat = if combined.chars().count() > DIFF_STAT_GUARD_CHARS {
            let head: String = combined.chars().take(DIFF_STAT_GUARD_CHARS).collect();
            format!("{head}\n…(摘要已截断)")
        } else {
            combined
        };
        Ok(WorktreeSummary {
            branch: branch.to_owned(),
            base_branch,
            dirty_files,
            commits_ahead,
            diff_stat,
        })
    }

    async fn merge_worktree(
        &self,
        repo_root: &Path,
        worktree_dir: &Path,
        branch: &str,
        expected_base_branch: Option<&str>,
        commit_message: &str,
    ) -> Result<String, WorkspaceError> {
        validate_branch_name(branch)?;
        let repo_lock = self.lock_repo(repo_root).await;
        let _guard = repo_lock.lock().await;

        // 1. 主仓库安全前置校验：禁止覆盖正在进行的手工合并/变基、禁止合入游离 HEAD、禁止漂移分支、禁止脏工作区。
        ensure_no_in_progress_op(repo_root).await?;
        let active_branch = current_branch(repo_root).await.ok_or_else(|| {
            WorkspaceError::Git(
                "主仓库当前处于游离 HEAD（detached HEAD），请先切回目标分支后再合并".into(),
            )
        })?;
        if let Some(expected) = expected_base_branch
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "HEAD")
            && active_branch != expected
        {
            return Err(WorkspaceError::Git(format!(
                "主仓库当前分支为 {active_branch}，与创建 worktree 时的基准分支 {expected} 不一致，已拒绝合并"
            )));
        }
        let main_status = run_git(repo_root, &["status", "--porcelain"]).await?;
        if !main_status.ok {
            return Err(WorkspaceError::Git(format!(
                "检查主仓库状态失败: {}",
                main_status.message()
            )));
        }
        if !main_status.stdout.trim().is_empty() {
            return Err(WorkspaceError::Git(
                "主仓库存在未提交改动，请先提交或暂存后再合并子会话分支".into(),
            ));
        }

        // 2. 若子 worktree 存在未提交改动，先安全自动提交至子分支（严禁静默跳过）。
        if worktree_dir.is_dir() {
            let msg = if commit_message.trim().is_empty() {
                format!("meshagent: merge {branch}")
            } else {
                commit_message.trim().to_owned()
            };
            auto_commit_dirty(worktree_dir, &msg).await?;
        }

        // 3. 合并子分支；仅当本次合并实际产生了 MERGE_HEAD 时才自动 abort，绝不误毁已有状态。
        let merged = run_git(
            repo_root,
            &[
                "-c",
                "commit.gpgsign=false",
                "merge",
                "--no-edit",
                "--no-verify",
                "--",
                branch,
            ],
        )
        .await?;
        if !merged.ok {
            if has_git_ref(repo_root, "MERGE_HEAD").await {
                let _ = run_git(repo_root, &["merge", "--abort"]).await;
            }
            return Err(WorkspaceError::Git(format!(
                "合并分支 {branch} 存在冲突或失败，已自动回滚并保留子分支: {}",
                merged.message()
            )));
        }
        let summary = merged.stdout.trim().to_owned();
        self.remove_worktree_locked(repo_root, worktree_dir, branch, true)
            .await?;
        Ok(if summary.is_empty() {
            format!("已合并分支 {branch} 并清理 worktree")
        } else {
            summary
        })
    }

    async fn remove_worktree(
        &self,
        repo_root: &Path,
        worktree_dir: &Path,
        branch: &str,
        delete_branch: bool,
    ) -> Result<(), WorkspaceError> {
        let repo_lock = self.lock_repo(repo_root).await;
        let _guard = repo_lock.lock().await;
        self.remove_worktree_locked(repo_root, worktree_dir, branch, delete_branch)
            .await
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

async fn auto_commit_dirty(worktree_dir: &Path, message: &str) -> Result<(), WorkspaceError> {
    let status = run_git(worktree_dir, &["status", "--porcelain"]).await?;
    if !status.ok {
        return Err(WorkspaceError::Git(format!(
            "检查子会话 worktree 状态失败: {}",
            status.message()
        )));
    }
    if status.stdout.trim().is_empty() {
        return Ok(());
    }
    let add = run_git(worktree_dir, &["add", "-A"]).await?;
    if !add.ok {
        return Err(WorkspaceError::Git(format!(
            "暂存子会话改动失败: {}",
            add.message()
        )));
    }
    let commit = run_git(
        worktree_dir,
        &[
            "-c",
            "user.name=MeshAgent",
            "-c",
            "user.email=meshagent@local",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--no-verify",
            "-m",
            message,
        ],
    )
    .await?;
    if !commit.ok {
        return Err(WorkspaceError::Git(format!(
            "自动提交子会话改动失败: {}",
            commit.message()
        )));
    }
    Ok(())
}

async fn ensure_no_in_progress_op(repo_root: &Path) -> Result<(), WorkspaceError> {
    for marker in ["MERGE_HEAD", "REBASE_HEAD", "CHERRY_PICK_HEAD"] {
        if has_git_ref(repo_root, marker).await {
            return Err(WorkspaceError::Git(format!(
                "主仓库存在未完成的 Git 操作（{marker}），已拒绝自动合并以避免破坏现场"
            )));
        }
    }
    Ok(())
}

async fn has_git_ref(repo_root: &Path, name: &str) -> bool {
    run_git(repo_root, &["rev-parse", "-q", "--verify", name])
        .await
        .is_ok_and(|out| out.ok)
}

async fn same_path(a: &Path, b: &Path) -> bool {
    let ca = tokio::fs::canonicalize(a)
        .await
        .unwrap_or_else(|_| a.to_path_buf());
    let cb = tokio::fs::canonicalize(b)
        .await
        .unwrap_or_else(|_| b.to_path_buf());
    ca == cb
}

fn validate_branch_name(branch: &str) -> Result<(), WorkspaceError> {
    let b = branch.trim();
    if b.is_empty()
        || b != branch
        || b.starts_with('-')
        || b.starts_with('/')
        || b.ends_with('/')
        || b.ends_with('.')
        || b.contains("..")
        || b.contains("@{")
        || b.contains("//")
        || b.bytes().any(|ch| {
            ch <= 0x20
                || ch == 0x7f
                || matches!(ch, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
        })
    {
        return Err(WorkspaceError::InvalidPath(format!(
            "非法的 Git 分支名: {branch}"
        )));
    }
    Ok(())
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

async fn current_branch(repo_root: &Path) -> Option<String> {
    let out = run_git(repo_root, &["symbolic-ref", "--short", "HEAD"])
        .await
        .ok()?;
    if out.ok && !out.stdout.trim().is_empty() {
        Some(out.stdout.trim().to_owned())
    } else {
        None
    }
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
