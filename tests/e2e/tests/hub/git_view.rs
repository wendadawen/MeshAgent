//! 通过真实 Hub RPC 与临时合成 Git 仓库，验证仓库子目录项目的只读 Git 状态、同名/中文/空格路径差异一致性与敏感路径拦截。

use std::path::Path;

use crate::common::*;
use mesh_protocol::{Command, ErrorCode, GitStatusFile, Reply};

fn write_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| format!("创建目录失败: {err}"))?;
    }
    std::fs::write(path, content).map_err(|err| format!("写入文件失败: {err}"))
}

fn find_status<'a>(
    files: &'a [GitStatusFile],
    path: &str,
    staged: bool,
) -> Result<&'a GitStatusFile, String> {
    files
        .iter()
        .find(|item| item.path == path && item.staged == staged)
        .ok_or_else(|| format!("未找到期望状态项 path={path:?} staged={staged}，实际: {files:?}"))
}

#[tokio::test]
async fn subdir_project_git_status_and_diff_match_exact_files() -> Result<(), String> {
    let tmp = temp_dir()?;
    let hub_dir = tmp.path().join("hub");
    let repo_root = tmp.path().join("中文 仓库");
    let subdir_rel = "子目录 app";
    let project_dir = repo_root.join(subdir_rel);
    std::fs::create_dir_all(&project_dir).map_err(|err| err.to_string())?;

    run_git(&repo_root, &["init"])?;
    write_file(&repo_root.join("README.md"), "root-v1\n")?;
    write_file(&repo_root.join("stable.txt"), "unchanged\n")?;
    write_file(&repo_root.join("alias.txt.md"), "root-v1\n")?;
    write_file(&project_dir.join("README.md"), "sub-v1\n")?;
    write_file(
        &project_dir.join(subdir_rel).join("README.md"),
        "nested-v1\n",
    )?;
    write_file(&repo_root.join("中文 说明.txt"), "root-staged-v1\n")?;
    write_file(&project_dir.join("中文 说明.txt"), "sub-staged-v1\n")?;
    write_file(&repo_root.join("旧 名字.txt"), "renamed-body\n")?;
    write_file(&repo_root.join(".env"), "ROOT_SECRET=old\n")?;
    run_git(&repo_root, &["add", "-A"])?;
    run_git(
        &repo_root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "初始提交",
        ],
    )?;

    // 1. 同名已跟踪未暂存修改（仓库根、子目录、与子目录同前缀的更深层目录）
    write_file(&repo_root.join("README.md"), "root-v2\n")?;
    write_file(&repo_root.join("alias.txt.md"), "root-alias-v2\n")?;
    write_file(&repo_root.join("  leading.txt"), "leading-name\n")?;
    write_file(&project_dir.join("README.md"), "sub-v2\n")?;
    write_file(
        &project_dir.join(subdir_rel).join("README.md"),
        "nested-v2\n",
    )?;

    // 2. 同名含中文与空格的已暂存修改
    write_file(&repo_root.join("中文 说明.txt"), "root-staged-v2\n")?;
    write_file(&project_dir.join("中文 说明.txt"), "sub-staged-v2\n")?;
    run_git(
        &repo_root,
        &["add", "中文 说明.txt", "子目录 app/中文 说明.txt"],
    )?;

    // 3. 含中文与空格的已暂存重命名
    run_git(&repo_root, &["mv", "旧 名字.txt", "子目录 app/新 名字.txt"])?;

    // 4. 同名含中文与空格的未跟踪文件（仓库根与子目录），以及文件名含 ` -> ` 的场景
    write_file(&repo_root.join("未跟踪 笔记.txt"), "root-untracked\n")?;
    write_file(&project_dir.join("未跟踪 笔记.txt"), "sub-untracked\n")?;
    write_file(&project_dir.join("a -> b.txt"), "arrow-untracked\n")?;

    // 5. 敏感凭据文件与指向 Hub 数据目录的仓库根软链接（不得出现在状态列表或差异输出中）
    write_file(&repo_root.join(".env"), "ROOT_SECRET=leaked\n")?;
    write_file(&project_dir.join(".env"), "SUB_SECRET=leaked\n")?;
    #[cfg(unix)]
    {
        let hub_secret = hub_dir.join("secrets").join("token.txt");
        write_file(&hub_secret, "HUB_SECRET=leaked\n")?;
        std::os::unix::fs::symlink(&hub_secret, project_dir.join("alias.txt.md"))
            .map_err(|err| err.to_string())?;
        std::os::unix::fs::symlink(hub_secret, repo_root.join("alias.txt"))
            .map_err(|err| format!("创建敏感软链接失败: {err}"))?;
    }

    let mut running = Running::boot(&hub_dir).await?;
    let (pool, _events) = running.connect("gitview").await?;
    let sid = create_session(&pool, "gitview", &project_dir).await?;

    let (dirty_files, commits) = rpc_expect!(
        &pool,
        "gitview",
        Command::WorkspaceGitGraph {
            session_id: sid.clone(),
            limit: Some(20),
            branch: None,
            search: None,
        },
        Reply::WorkspaceGitGraph { dirty_files, commits, .. } => (dirty_files, commits)
    );

    assert!(!dirty_files.is_empty());
    assert!(
        dirty_files.iter().any(|f| f.path == ".env"),
        "用户项目内 .env 应正常显示在未提交列表: {dirty_files:?}"
    );
    assert!(
        dirty_files.iter().all(|f| f.path != "alias.txt"),
        "指向 Hub 数据目录的软链接不应出现在未提交列表: {dirty_files:?}"
    );

    let expectations: &[(&str, bool, &str, &str, &[&str])] = &[
        (
            "README.md",
            false,
            "M",
            "+root-v2",
            &["sub-v2", "nested-v2"],
        ),
        (
            "子目录 app/README.md",
            false,
            "M",
            "+sub-v2",
            &["root-v2", "nested-v2"],
        ),
        (
            "子目录 app/子目录 app/README.md",
            false,
            "M",
            "+nested-v2",
            &["root-v2", "sub-v2"],
        ),
        (
            "中文 说明.txt",
            true,
            "M",
            "+root-staged-v2",
            &["sub-staged-v2"],
        ),
        (
            "子目录 app/中文 说明.txt",
            true,
            "M",
            "+sub-staged-v2",
            &["root-staged-v2"],
        ),
        (
            "子目录 app/新 名字.txt",
            true,
            "R",
            "rename from 旧 名字.txt",
            &[],
        ),
        (
            "未跟踪 笔记.txt",
            false,
            "?",
            "+root-untracked",
            &["sub-untracked"],
        ),
        (
            "子目录 app/未跟踪 笔记.txt",
            false,
            "?",
            "+sub-untracked",
            &["root-untracked"],
        ),
        ("子目录 app/a -> b.txt", false, "?", "+arrow-untracked", &[]),
        ("alias.txt.md", false, "M", "+root-alias-v2", &[]),
        ("  leading.txt", false, "?", "+leading-name", &[]),
    ];

    for (path, staged, status, must_contain, must_not_contain) in expectations {
        let entry = find_status(&dirty_files, path, *staged)?;
        assert_eq!(entry.status, *status, "路径 {path} 状态不符");
        let diff = rpc_expect!(
            &pool,
            "gitview",
            Command::WorkspaceGitDiff {
                session_id: sid.clone(),
                path: Some(entry.path.clone()),
                scope: if entry.staged {
                    mesh_protocol::GitDiffScope::Staged
                } else {
                    mesh_protocol::GitDiffScope::Unstaged
                },
                path_in_repo: true,
                base_sha: None,
                head_sha: None,
            },
            Reply::WorkspaceGitDiff { diff, .. } => diff
        );
        assert!(
            diff.contains(must_contain),
            "路径 {path} (staged={staged}) diff 缺少 {must_contain:?}，实际:\n{diff}"
        );
        for forbidden in *must_not_contain {
            assert!(
                !diff.contains(forbidden),
                "路径 {path} (staged={staged}) diff 错读了 {forbidden:?}，实际:\n{diff}"
            );
        }
    }

    // 全部未提交差异不得泄露 Hub 内部文件，但正常包含用户普通与 .env 改动
    let all_diff = rpc_expect!(
        &pool,
        "gitview",
        Command::WorkspaceGitDiff {
            session_id: sid.clone(),
            path: None,
            scope: mesh_protocol::GitDiffScope::Unstaged,
            path_in_repo: true,
            base_sha: None,
            head_sha: None,
        },
        Reply::WorkspaceGitDiff { diff, .. } => diff
    );
    assert!(all_diff.contains("+root-v2") && all_diff.contains("+sub-v2"));
    assert!(all_diff.contains("ROOT_SECRET=leaked"));
    assert!(!all_diff.contains("HUB_SECRET=leaked"));

    let clean = rpc(
        &pool,
        "gitview",
        Command::WorkspaceGitDiff {
            session_id: sid.clone(),
            path: Some("stable.txt".into()),
            scope: mesh_protocol::GitDiffScope::Unstaged,
            path_in_repo: true,
            base_sha: None,
            head_sha: None,
        },
    )
    .await?;
    assert!(
        matches!(clean, Reply::WorkspaceGitDiff{diff,..} if diff.is_empty()),
        "已跟踪且无改动的文件不能被当作新增文件"
    );

    // 用户 .env 单文件 diff 正常放行；指向 Hub 数据目录的软链接依然拒绝
    let env_diff = rpc_expect!(
        &pool,
        "gitview",
        Command::WorkspaceGitDiff {
            session_id: sid.clone(),
            path: Some(".env".into()),
            scope: mesh_protocol::GitDiffScope::Unstaged,
            path_in_repo: true,
            base_sha: None,
            head_sha: None,
        },
        Reply::WorkspaceGitDiff { diff, .. } => diff
    );
    assert!(env_diff.contains("+ROOT_SECRET=leaked"));
    #[cfg(unix)]
    pairing::assert_remote_code(
        &pool,
        "gitview",
        Command::WorkspaceGitDiff {
            session_id: sid.clone(),
            path: Some("alias.txt".into()),
            scope: mesh_protocol::GitDiffScope::Unstaged,
            path_in_repo: true,
            base_sha: None,
            head_sha: None,
        },
        ErrorCode::FileAccessDenied,
    )
    .await?;

    // 提交详情在子目录会话下正确列出含中文、空格与 .env 的文件
    let head = commits.first().ok_or("缺少初始提交")?;
    let detail = rpc_expect!(
        &pool,
        "gitview",
        Command::WorkspaceGitCommit {
            session_id: sid.clone(),
            sha: head.sha.clone(),
            path: None,
        },
        Reply::WorkspaceGitCommit(detail) => detail
    );
    assert!(
        detail
            .files
            .iter()
            .any(|f| f.path == "子目录 app/中文 说明.txt")
    );
    assert!(detail.files.iter().any(|f| f.path == ".env"));

    // 提交详情按单文件精确拉取应返回该文件 diff，用户 .env 同样可读
    let single = rpc_expect!(
        &pool,
        "gitview",
        Command::WorkspaceGitCommit {
            session_id: sid.clone(),
            sha: head.sha.clone(),
            path: Some("子目录 app/中文 说明.txt".into()),
        },
        Reply::WorkspaceGitCommit(single) => single
    );
    assert!(single.diff.contains("中文 说明.txt"));
    assert!(single.diff.contains("+sub-staged-v1"));
    assert!(!single.truncated);
    assert_eq!(single.diff.matches("diff --git ").count(), 1);
    for other in [
        "root-staged-v1",
        "root-v1",
        "sub-v1",
        "nested-v1",
        "ROOT_SECRET",
    ] {
        assert!(!single.diff.contains(other), "单文件回包混入了 {other}");
    }
    let env_commit = rpc_expect!(
        &pool,
        "gitview",
        Command::WorkspaceGitCommit {
            session_id: sid.clone(),
            sha: head.sha.clone(),
            path: Some(".env".into()),
        },
        Reply::WorkspaceGitCommit(detail) => detail
    );
    assert!(env_commit.diff.contains("+ROOT_SECRET=old"));

    // 切出特性分支后提交 + 叠加未提交改动，验证分支总改动 RPC 自动识别切出基线并合并全量净改动
    let orig_branch = run_git(&repo_root, &["symbolic-ref", "--short", "HEAD"])?
        .trim()
        .to_owned();
    run_git(&repo_root, &["checkout", "-b", "feat/e2e-branch-diff"])?;
    write_file(&repo_root.join("branch_only.txt"), "branch-v1\n")?;
    run_git(&repo_root, &["add", "branch_only.txt"])?;
    run_git(
        &repo_root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "feat: branch diff commit",
        ],
    )?;
    write_file(
        &repo_root.join("branch_only.txt"),
        "branch-v1\nworktree-v2\n",
    )?;
    let branch_summary = rpc_expect!(
        &pool,
        "gitview",
        Command::WorkspaceGitBranchDiff {
            session_id: sid.clone(),
            base_ref: None,
            path: None,
            include_diff: false,
        },
        Reply::WorkspaceGitBranchDiff(detail) => detail
    );
    assert_eq!(
        branch_summary.current_branch.as_deref(),
        Some("feat/e2e-branch-diff")
    );
    assert_eq!(
        branch_summary.base_ref.as_deref(),
        Some(orig_branch.as_str())
    );
    assert_eq!(branch_summary.commit_count, 1);
    assert!(
        branch_summary
            .files
            .iter()
            .any(|f| f.path == "branch_only.txt")
    );
    let branch_single = rpc_expect!(
        &pool,
        "gitview",
        Command::WorkspaceGitBranchDiff {
            session_id: sid,
            base_ref: None,
            path: Some("branch_only.txt".into()),
            include_diff: false,
        },
        Reply::WorkspaceGitBranchDiff(detail) => detail
    );
    assert!(branch_single.diff.contains("+branch-v1"));
    assert!(branch_single.diff.contains("+worktree-v2"));

    // 非 Git 目录保持原契约：git_graph 报 Workspace 错误，git_diff 返回空差异
    let non_git_dir = tmp.path().join("非仓库 目录");
    write_file(&non_git_dir.join("note.txt"), "plain\n")?;
    let non_git_sid = create_session(&pool, "gitview", &non_git_dir).await?;
    pairing::assert_remote_code(
        &pool,
        "gitview",
        Command::WorkspaceGitGraph {
            session_id: non_git_sid.clone(),
            limit: Some(20),
            branch: None,
            search: None,
        },
        ErrorCode::Workspace,
    )
    .await?;
    let (non_git_diff, truncated) = rpc_expect!(
        &pool,
        "gitview",
        Command::WorkspaceGitDiff {
            session_id: non_git_sid,
            path: Some("note.txt".into()),
            scope: mesh_protocol::GitDiffScope::Unstaged,
            path_in_repo: false,
            base_sha: None,
            head_sha: None,
        },
        Reply::WorkspaceGitDiff {
            diff, truncated, ..
        } => (diff, truncated)
    );
    assert!(non_git_diff.is_empty() && !truncated);

    let _ = pool.disconnect("gitview").await;
    running.shutdown_async().await;
    Ok(())
}
