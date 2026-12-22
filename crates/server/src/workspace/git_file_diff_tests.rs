//! 多模式 Git Diff、回合提交区间回退、子目录同名/删文件精确换算与单文件实时状态标注测试。

use std::path::PathBuf;

use mesh_protocol::{GitDiffScope, GitDiffSource};

use crate::workspace::files::LocalFileSystem;
use crate::workspace::git::{LocalGitOps, read_head_sha};
use crate::workspace::test_support::{TestDir, git, git_commit, git_commit_staged};
use crate::workspace::traits::{GitDiffQuery, WorkspaceError};

#[tokio::test]
async fn dual_staged_unstaged_and_commit_range_and_last_commit_fallback()
-> Result<(), WorkspaceError> {
    let dir = TestDir::new("git-file-diff-modes");
    let root = dir.path();
    git(root, &["init"]);
    std::fs::write(root.join("app.rs"), "fn main() {\n    let v = 1;\n}\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "initial");
    let base_sha = read_head_sha(root)
        .await
        .ok_or_else(|| WorkspaceError::Git("missing base sha".into()))?;

    let ops = LocalGitOps::with_data_dir(PathBuf::new());

    // 1) 同时存在已暂存与未暂存改动：Auto 展示相对 HEAD 的合并改动，并回传双侧脏标记，支持按范围切换。
    std::fs::write(root.join("app.rs"), "fn main() {\n    let v = 2;\n}\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git(root, &["add", "app.rs"]);
    std::fs::write(
        root.join("app.rs"),
        "fn main() {\n    let v = 2;\n    let w = 3;\n}\n",
    )
    .map_err(|e| WorkspaceError::Io(e.to_string()))?;

    let auto_dual = ops
        .git_diff(
            root,
            GitDiffQuery {
                path: Some("app.rs"),
                scope: GitDiffScope::Auto,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(auto_dual.source, GitDiffSource::Head);
    assert!(auto_dual.has_unstaged && auto_dual.has_staged);
    assert!(auto_dual.diff.contains("+    let v = 2;"));
    assert!(auto_dual.diff.contains("+    let w = 3;"));

    let staged_only = ops
        .git_diff(
            root,
            GitDiffQuery {
                path: Some("app.rs"),
                scope: GitDiffScope::Staged,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(staged_only.source, GitDiffSource::Staged);
    assert!(staged_only.diff.contains("+    let v = 2;"));
    assert!(!staged_only.diff.contains("let w = 3"));

    let unstaged_only = ops
        .git_diff(
            root,
            GitDiffQuery {
                path: Some("app.rs"),
                scope: GitDiffScope::Unstaged,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(unstaged_only.source, GitDiffSource::Unstaged);
    assert!(unstaged_only.diff.contains("+    let w = 3;"));

    // 2) 本轮连续提交 2 笔：Auto 传入 base_sha/head_sha 时，精准返回 TurnCommit 合并净 Diff。
    git_commit_staged(root, "step 1: v=2");
    git(root, &["add", "app.rs"]);
    git_commit_staged(root, "step 2: add w");
    let head_sha = read_head_sha(root)
        .await
        .ok_or_else(|| WorkspaceError::Git("missing head sha".into()))?;
    assert_ne!(base_sha, head_sha);

    let turn_res = ops
        .git_diff(
            root,
            GitDiffQuery {
                path: Some("app.rs"),
                scope: GitDiffScope::Auto,
                base_sha: Some(&base_sha),
                head_sha: Some(&head_sha),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(turn_res.source, GitDiffSource::TurnCommit);
    assert!(!turn_res.has_unstaged && !turn_res.has_staged);
    assert!(turn_res.diff.contains("+    let v = 2;"));
    assert!(turn_res.diff.contains("+    let w = 3;"));
    let commit = turn_res
        .commit
        .ok_or_else(|| WorkspaceError::Git("missing commit meta".into()))?;
    assert_eq!(commit.sha, head_sha);
    assert_eq!(commit.commit_count, 2);
    assert!(commit.base_short_sha.is_some());

    // 3) 无回合锚点（如用户事后手动提交）：Auto 回退查询该文件最近一次提交（LastCommit）。
    let last_res = ops
        .git_diff(
            root,
            GitDiffQuery {
                path: Some("app.rs"),
                scope: GitDiffScope::Auto,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(last_res.source, GitDiffSource::LastCommit);
    assert!(last_res.diff.contains("+    let w = 3;"));
    assert_eq!(last_res.commit.as_ref().map(|c| c.commit_count), Some(1));

    // 4) 纯空白提交开启 -w 时停留在 TurnCommit 而非误落回更早提交。
    let pre_ws = head_sha.clone();
    std::fs::write(
        root.join("app.rs"),
        "fn main() {\n        let v = 2;\n    let w = 3;\n}\n",
    )
    .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git(root, &["add", "app.rs"]);
    git_commit_staged(root, "format only");
    let post_ws = read_head_sha(root)
        .await
        .ok_or_else(|| WorkspaceError::Git("missing post_ws".into()))?;
    let ws_res = ops
        .git_diff(
            root,
            GitDiffQuery {
                path: Some("app.rs"),
                scope: GitDiffScope::Auto,
                base_sha: Some(&pre_ws),
                head_sha: Some(&post_ws),
                ignore_whitespace: true,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(ws_res.source, GitDiffSource::TurnCommit);
    assert!(ws_res.diff.trim().is_empty());
    assert_eq!(
        ws_res.commit.as_ref().map(|c| c.sha.as_str()),
        Some(post_ws.as_str())
    );

    Ok(())
}

#[tokio::test]
async fn subdir_cwd_resolves_same_name_deleted_files_and_annotates_single_file_status()
-> Result<(), WorkspaceError> {
    let dir = TestDir::new("git-subdir-exact");
    let root = dir.path();
    let sub = root.join("sub");
    let deep = sub.join("nested");
    std::fs::create_dir_all(&deep).map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git(root, &["init"]);
    std::fs::write(root.join("README.md"), "root-v1\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(sub.join("README.md"), "sub-v1\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(sub.join("gone.txt"), "goodbye-line\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(deep.join("mod.rs"), "pub fn old() {}\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "init");

    // 根目录和子目录都有同名 README.md，且同时修改；子目录删除 gone.txt；深层文件修改 mod.rs。
    std::fs::write(root.join("README.md"), "root-v2\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(sub.join("README.md"), "sub-v2\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::remove_file(sub.join("gone.txt")).map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(deep.join("mod.rs"), "pub fn fresh() {}\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;

    let ops = LocalGitOps::with_data_dir(PathBuf::new());

    // 1) 子目录会话传 path_in_repo=false 时，绝不误读仓库根的同名 README.md。
    let sub_readme = ops
        .git_diff(
            &sub,
            GitDiffQuery {
                path: Some("README.md"),
                scope: GitDiffScope::Auto,
                path_in_repo: false,
                ..Default::default()
            },
        )
        .await?;
    assert!(sub_readme.diff.contains("+sub-v2"));
    assert!(!sub_readme.diff.contains("root-v2"));

    // 2) 子目录会话查询已删除文件（磁盘上已不存在）仍精准换算为 sub/gone.txt 并返回删除 Diff。
    let deleted_diff = ops
        .git_diff(
            &sub,
            GitDiffQuery {
                path: Some("gone.txt"),
                scope: GitDiffScope::Auto,
                path_in_repo: false,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(deleted_diff.source, GitDiffSource::Unstaged);
    assert!(deleted_diff.diff.contains("-goodbye-line"));

    // 3) git_graph 在子目录会话下返回 repo_prefix = Some("sub")。
    let graph = ops.git_graph(&sub, 10, None, None).await?;
    assert_eq!(graph.repo_prefix.as_deref(), Some("sub"));

    // 4) 单文件读取直出实时 Git 状态与仓库根路径（不依赖目录树是否展开），且敏感文件保持空白。
    let fs = LocalFileSystem::with_data_dir(root.join(".hub_data"));
    let canon_sub = std::fs::canonicalize(&sub).map_err(|e| WorkspaceError::Io(e.to_string()))?;
    let canon_mod = std::fs::canonicalize(deep.join("mod.rs"))
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    let mut content = fs.read_external_file(&canon_mod).await?;
    content.path = "nested/mod.rs".into();
    fs.annotate_file_git_status(&canon_sub, &canon_mod, &mut content)
        .await;
    assert_eq!(content.git_status.as_deref(), Some("M"));
    assert!(!content.git_staged);
    assert_eq!(content.git_path.as_deref(), Some("sub/nested/mod.rs"));

    Ok(())
}
