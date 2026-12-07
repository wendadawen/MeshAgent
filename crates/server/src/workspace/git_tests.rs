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
                "-c",
                "commit.gpgsign=false",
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
async fn worktree_lifecycle_summarize_merge_and_archive_snapshot() -> Result<(), WorkspaceError> {
    let root = init_temp_repo().await?;
    let ops = LocalGitOps::new();
    let detected = ops.repo_root(&root).await?;
    assert!(detected.is_some());

    let wt_base = std::env::temp_dir().join(format!("mesh-wt-{}", uuid::Uuid::new_v4()));
    // 1. 正常创建、未提交摘要与安全合并
    let wt1 = wt_base.join("wt1");
    let handle = ops.create_worktree(&root, &wt1, "mesh/p1-c1").await?;
    assert_eq!(handle.branch, "mesh/p1-c1");
    tokio::fs::write(wt1.join("feat.txt"), "phase4\n")
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;

    let summary = ops.summarize_worktree(&root, &wt1, "mesh/p1-c1").await?;
    assert!(summary.dirty_files.iter().any(|f| f.contains("feat.txt")));

    let merged = ops
        .merge_worktree(
            &root,
            &wt1,
            "mesh/p1-c1",
            Some(&handle.base_branch),
            "merge c1",
        )
        .await?;
    assert!(!merged.is_empty());
    assert!(!wt1.exists());
    assert!(root.join("feat.txt").is_file());

    // 2. 归档清理（delete_branch = false）：未提交改动必须自动提交到保留分支，绝不丢代码
    let wt2 = wt_base.join("wt2");
    ops.create_worktree(&root, &wt2, "mesh/p1-c2").await?;
    tokio::fs::write(wt2.join("uncommitted.txt"), "keep-me\n")
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    ops.remove_worktree(&root, &wt2, "mesh/p1-c2", false)
        .await?;
    assert!(!wt2.exists());
    let show = run_git(&root, &["show", "mesh/p1-c2:uncommitted.txt"]).await?;
    assert!(show.ok, "保留分支应包含归档前自动提交的未保存改动");
    assert_eq!(show.stdout.trim(), "keep-me");

    let _ = tokio::fs::remove_dir_all(&wt_base).await;
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn merge_rejects_dirty_main_branch_drift_detached_head_and_conflict()
-> Result<(), WorkspaceError> {
    let root = init_temp_repo().await?;
    let ops = LocalGitOps::new();

    // 创建子 worktree 并写入改动（放在仓库外独立目录，模拟真实 ~/.meshagent/sessions/<id>/worktree）
    let wt_base = std::env::temp_dir().join(format!("mesh-wt-guard-{}", uuid::Uuid::new_v4()));
    let wt = wt_base.join("wt-guard");
    let handle = ops.create_worktree(&root, &wt, "mesh/p1-guard").await?;
    tokio::fs::write(wt.join("README.md"), "child-line\n")
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;

    // 1. 主仓库脏工作区必须拒绝合并，不能静默吞掉用户改动
    tokio::fs::write(root.join("dirty.txt"), "wip\n")
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    let dirty_err = ops
        .merge_worktree(&root, &wt, "mesh/p1-guard", Some(&handle.base_branch), "")
        .await;
    assert!(dirty_err.is_err());
    let _ = tokio::fs::remove_file(root.join("dirty.txt")).await;

    // 2. 主仓库分支漂移必须拒绝合并
    assert!(
        run_git(&root, &["checkout", "-b", "other-branch"])
            .await?
            .ok
    );
    let drift_err = ops
        .merge_worktree(&root, &wt, "mesh/p1-guard", Some(&handle.base_branch), "")
        .await;
    assert!(drift_err.is_err());

    // 3. 主仓库处于 detached HEAD 必须拒绝合并
    assert!(run_git(&root, &["checkout", "--detach", "HEAD"]).await?.ok);
    let detach_err = ops
        .merge_worktree(&root, &wt, "mesh/p1-guard", None, "")
        .await;
    assert!(detach_err.is_err());

    // 4. 切回基准分支并制造冲突：自动 merge --abort 恢复干净状态且保留子分支
    assert!(run_git(&root, &["checkout", &handle.base_branch]).await?.ok);
    tokio::fs::write(root.join("README.md"), "main-conflict-line\n")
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
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "main change",
            ],
        )
        .await?
        .ok
    );
    let conflict_err = ops
        .merge_worktree(&root, &wt, "mesh/p1-guard", Some(&handle.base_branch), "")
        .await;
    assert!(conflict_err.is_err());
    assert!(
        !has_git_ref(&root, "MERGE_HEAD").await,
        "冲突回滚后不应残留 MERGE_HEAD"
    );
    assert!(
        has_git_ref(&root, "refs/heads/mesh/p1-guard").await,
        "冲突后应保留子分支供人工或父会话处理"
    );

    let _ = tokio::fs::remove_dir_all(&wt_base).await;
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn rejects_empty_repo_and_invalid_branch_names() -> Result<(), WorkspaceError> {
    let empty = std::env::temp_dir().join(format!("mesh-git-empty-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&empty)
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    assert!(run_git(&empty, &["init"]).await?.ok);
    let ops = LocalGitOps::new();
    let err = ops
        .create_worktree(&empty, &empty.join(".wt"), "mesh/a-b")
        .await;
    assert!(err.is_err());
    assert!(validate_branch_name("-evil").is_err());
    assert!(validate_branch_name("a..b").is_err());
    assert!(validate_branch_name("mesh/p1-c1").is_ok());
    let _ = tokio::fs::remove_dir_all(&empty).await;
    Ok(())
}

#[tokio::test]
async fn git_graph_and_commit_detail_work_on_real_repo() -> Result<(), WorkspaceError> {
    let root = init_temp_repo().await?;
    tokio::fs::write(root.join("note.txt"), "line1\nline2\n")
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    assert!(run_git(&root, &["add", "note.txt"]).await?.ok);
    assert!(
        run_git(
            &root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@local",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "add note",
            ],
        )
        .await?
        .ok
    );
    tokio::fs::write(root.join("dirty.txt"), "untracked")
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;

    let ops = LocalGitOps::new();
    let graph = ops.git_graph(&root, 20, None, None).await?;
    assert!(!graph.branches.is_empty());
    assert_eq!(graph.dirty_count, 1);
    assert_eq!(graph.dirty_files.len(), 1);
    assert_eq!(graph.dirty_files[0].path, "dirty.txt");
    let (dirty_diff, _) = ops.git_diff(&root, Some("dirty.txt"), false).await?;
    assert!(dirty_diff.contains("+untracked"));
    assert!(graph.commits.len() >= 2);
    let head = graph
        .commits
        .first()
        .ok_or_else(|| WorkspaceError::Git("missing head".into()))?;
    assert_eq!(head.message, "add note");

    let detail = ops.git_commit_detail(&root, &head.sha).await?;
    assert_eq!(detail.sha, head.sha);
    assert!(
        detail
            .files
            .iter()
            .any(|f| f.path == "note.txt" && f.additions == 2)
    );
    assert!(detail.diff.contains("+line1"));

    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}
