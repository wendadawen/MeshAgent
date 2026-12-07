//! 本机 Git worktree 隔离实现：为子会话提供独立副本、改动摘要、安全合并与归档清理。

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;

use crate::workspace::traits::{GitOps, WorkspaceError, WorktreeHandle, WorktreeSummary};

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const DIFF_STAT_GUARD_CHARS: usize = 16_000;

/// 基于本机 `git` CLI 的 worktree 实现。
#[derive(Debug, Default, Clone)]
pub struct LocalGitOps;

impl LocalGitOps {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl GitOps for LocalGitOps {
    async fn repo_root(&self, dir: &Path) -> Result<Option<PathBuf>, WorkspaceError> {
        if !dir.is_dir() {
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
        let head = run_git(repo_root, &["rev-parse", "--verify", "HEAD"]).await?;
        if !head.ok {
            return Err(WorkspaceError::Git(
                "Git 仓库尚无任何提交，无法创建隔离 worktree".into(),
            ));
        }
        let base_branch = current_branch(repo_root).await;
        if let Some(parent) = worktree_dir.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|err| WorkspaceError::Io(err.to_string()))?;
        }
        if worktree_dir.exists() {
            let _ = self
                .remove_worktree(repo_root, worktree_dir, branch, false)
                .await;
        }
        let dir_str = worktree_dir.to_string_lossy().into_owned();
        let added = run_git(
            repo_root,
            &["worktree", "add", "-b", branch, &dir_str, "HEAD"],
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
        let base_branch = current_branch(repo_root).await;
        let dirty_files = if worktree_dir.is_dir() {
            let status = run_git(worktree_dir, &["status", "--porcelain"]).await?;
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
            &["rev-list", "--count", &format!("HEAD..{branch}")],
        )
        .await?;
        let commits_ahead = if ahead_out.ok {
            ahead_out.stdout.trim().parse::<u32>().unwrap_or(0)
        } else {
            0
        };
        let mut stats = Vec::new();
        let branch_stat =
            run_git(repo_root, &["diff", "--stat", &format!("HEAD...{branch}")]).await?;
        if branch_stat.ok && !branch_stat.stdout.trim().is_empty() {
            stats.push(format!("已提交改动:\n{}", branch_stat.stdout.trim()));
        }
        if worktree_dir.is_dir() {
            let wt_stat = run_git(worktree_dir, &["diff", "--stat", "HEAD"]).await?;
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
        commit_message: &str,
    ) -> Result<String, WorkspaceError> {
        if worktree_dir.is_dir() {
            let status = run_git(worktree_dir, &["status", "--porcelain"]).await?;
            if status.ok && !status.stdout.trim().is_empty() {
                let add = run_git(worktree_dir, &["add", "-A"]).await?;
                if !add.ok {
                    return Err(WorkspaceError::Git(format!(
                        "暂存子会话改动失败: {}",
                        add.message()
                    )));
                }
                let msg = if commit_message.trim().is_empty() {
                    format!("meshagent: merge {branch}")
                } else {
                    commit_message.trim().to_owned()
                };
                let commit = run_git(
                    worktree_dir,
                    &[
                        "-c",
                        "user.name=MeshAgent",
                        "-c",
                        "user.email=meshagent@local",
                        "commit",
                        "-m",
                        &msg,
                    ],
                )
                .await?;
                if !commit.ok {
                    return Err(WorkspaceError::Git(format!(
                        "自动提交子会话改动失败: {}",
                        commit.message()
                    )));
                }
            }
        }
        let merged = run_git(repo_root, &["merge", "--no-edit", branch]).await?;
        if !merged.ok {
            let _ = run_git(repo_root, &["merge", "--abort"]).await;
            return Err(WorkspaceError::Git(format!(
                "合并分支 {branch} 存在冲突，已自动回滚并保留子分支: {}",
                merged.message()
            )));
        }
        let summary = merged.stdout.trim().to_owned();
        self.remove_worktree(repo_root, worktree_dir, branch, true)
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
        let dir_str = worktree_dir.to_string_lossy().into_owned();
        let _ = run_git(repo_root, &["worktree", "remove", "--force", &dir_str]).await;
        if worktree_dir.exists() {
            let _ = tokio::fs::remove_dir_all(worktree_dir).await;
        }
        let _ = run_git(repo_root, &["worktree", "prune"]).await;
        if delete_branch && !branch.trim().is_empty() {
            let _ = run_git(repo_root, &["branch", "-D", branch]).await;
        }
        Ok(())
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

async fn current_branch(repo_root: &Path) -> String {
    if let Ok(out) = run_git(repo_root, &["symbolic-ref", "--short", "HEAD"]).await
        && out.ok
        && !out.stdout.trim().is_empty()
    {
        return out.stdout.trim().to_owned();
    }
    "HEAD".to_owned()
}

async fn run_git(dir: &Path, args: &[&str]) -> Result<GitOut, WorkspaceError> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args).kill_on_drop(true);
    let output = tokio::time::timeout(GIT_TIMEOUT, cmd.output())
        .await
        .map_err(|_| WorkspaceError::Git(format!("git {} 超时", args.join(" "))))?
        .map_err(|err| WorkspaceError::Git(format!("执行 git 失败: {err}")))?;
    Ok(GitOut {
        ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn init_temp_repo() -> Result<PathBuf, WorkspaceError> {
        let root = std::env::temp_dir().join(format!("mesh-git-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))?;
        assert!(run_git(&root, &["init"]).await?.ok);
        tokio::fs::write(root.join("README.md"), "hello\n")
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))?;
        assert!(run_git(&root, &["add", "-A"]).await?.ok);
        assert!(
            run_git(
                &root,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@local",
                    "commit",
                    "-m",
                    "init",
                ],
            )
            .await?
            .ok
        );
        Ok(root)
    }

    #[tokio::test]
    async fn worktree_lifecycle_summarize_merge_and_archive_preserve() -> Result<(), WorkspaceError>
    {
        let git = LocalGitOps::new();
        let repo = init_temp_repo().await?;
        let wt1 = repo
            .parent()
            .unwrap_or(&repo)
            .join(format!("wt1-{}", uuid::Uuid::new_v4()));
        let wt2 = repo
            .parent()
            .unwrap_or(&repo)
            .join(format!("wt2-{}", uuid::Uuid::new_v4()));

        assert!(git.repo_root(&repo).await?.is_some());
        let handle = git.create_worktree(&repo, &wt1, "mesh/p1-c1").await?;
        assert_eq!(handle.branch, "mesh/p1-c1");
        tokio::fs::write(wt1.join("feature.txt"), "from child\n")
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))?;

        let summary = git.summarize_worktree(&repo, &wt1, "mesh/p1-c1").await?;
        assert!(
            summary
                .dirty_files
                .iter()
                .any(|f| f.contains("feature.txt"))
        );

        git.merge_worktree(&repo, &wt1, "mesh/p1-c1", "child work")
            .await?;
        assert!(!wt1.exists());
        assert_eq!(
            tokio::fs::read_to_string(repo.join("feature.txt"))
                .await
                .unwrap_or_default(),
            "from child\n"
        );

        // 归档模式清理 worktree 目录但保留未合并分支。
        git.create_worktree(&repo, &wt2, "mesh/p1-c2").await?;
        git.remove_worktree(&repo, &wt2, "mesh/p1-c2", false)
            .await?;
        assert!(!wt2.exists());
        let check = run_git(&repo, &["rev-parse", "--verify", "mesh/p1-c2"]).await?;
        assert!(check.ok);

        let _ = tokio::fs::remove_dir_all(&repo).await;
        Ok(())
    }
}
