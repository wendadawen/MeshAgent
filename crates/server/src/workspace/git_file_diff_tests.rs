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

    // 2) 本轮连续提交 2 笔：Turn 传入 base_sha/head_sha 时，精准返回 TurnCommit 合并净 Diff。
    git_commit_staged(root, "step 1: v=2");
    git(root, &["add", "app.rs"]);
    git_commit_staged(root, "step 2: add w");
    let head_sha = read_head_sha(root)
        .await
        .ok_or_else(|| WorkspaceError::Git("missing head sha".into()))?;
    assert_ne!(base_sha, head_sha);

    std::fs::write(root.join("app.rs"), "later").unwrap();
    let turn_res = ops
        .git_diff(
            root,
            GitDiffQuery {
                path: Some("app.rs"),
                scope: GitDiffScope::Turn,
                base_sha: Some(&base_sha),
                head_sha: Some(&head_sha),
                ..Default::default()
            },
        )
        .await?;
    git(root, &["restore", "app.rs"]);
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

    // 4) 过期/不存在的 base_sha 不应阻断单文件 Diff，Auto 必须平滑回退到 LastCommit。
    let stale_base_res = ops
        .git_diff(
            root,
            GitDiffQuery {
                path: Some("app.rs"),
                scope: GitDiffScope::Auto,
                base_sha: Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
                head_sha: Some(&head_sha),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(stale_base_res.source, GitDiffSource::LastCommit);
    assert!(stale_base_res.diff.contains("+    let w = 3;"));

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

#[tokio::test]
async fn single_file_diff_blocks_hub_internal_rename_and_preserves_incremental_rename_patch()
-> Result<(), WorkspaceError> {
    let dir = TestDir::new("git-diff-rename");
    let root = dir.path();
    git(root, &["init"]);
    std::fs::create_dir_all(root.join("secrets")).map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(
        root.join("secrets/hub.key"),
        "HUB_KEY=secret_val_1\nLINE=2\n",
    )
    .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(
        root.join("before.rs"),
        "pub fn calc() -> i32 {\n    10\n}\npub fn stay() -> i32 {\n    99\n}\n",
    )
    .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "init");
    let base_sha = read_head_sha(root)
        .await
        .ok_or_else(|| WorkspaceError::Git("missing base sha".into()))?;

    // 1) 工作区暂存重命名：Hub 内部 secrets/hub.key -> exported.txt 须拦截；普通源码重命名保留增量补丁。
    git(root, &["mv", "secrets/hub.key", "exported.txt"]);
    std::fs::write(root.join("exported.txt"), "HUB_KEY=secret_val_1\nLINE=3\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git(root, &["mv", "before.rs", "after.rs"]);
    std::fs::write(
        root.join("after.rs"),
        "pub fn calc() -> i32 {\n    20\n}\npub fn stay() -> i32 {\n    99\n}\n",
    )
    .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git(root, &["add", "after.rs"]);

    let ops = LocalGitOps::with_data_dir(root.to_path_buf());
    for scope in [
        GitDiffScope::Auto,
        GitDiffScope::Staged,
        GitDiffScope::Unstaged,
        GitDiffScope::Head,
    ] {
        assert!(
            matches!(
                ops.git_diff(
                    root,
                    GitDiffQuery {
                        path: Some("exported.txt"),
                        scope,
                        ..Default::default()
                    },
                )
                .await,
                Err(WorkspaceError::FileAccessDenied(_))
            ),
            "scope {scope:?} 必须拦截 Hub 内部文件重命名"
        );
    }

    // 非 Hub 内部暂存重命名应返回真实增量 rename 补丁而非全量新增。
    let staged_rename = ops
        .git_diff(
            root,
            GitDiffQuery {
                path: Some("after.rs"),
                scope: GitDiffScope::Auto,
                ..Default::default()
            },
        )
        .await?;
    assert!(staged_rename.diff.contains("rename from before.rs"));
    assert!(staged_rename.diff.contains("rename to after.rs"));
    assert!(staged_rename.diff.contains("-    10\n+    20"));

    // 2) 提交后通过 TurnCommit / LastCommit 查询：Hub 内部重命名继续拒绝，普通重命名继续保留增量补丁。
    git(root, &["add", "exported.txt"]);
    git_commit_staged(root, "commit renames");
    let head_sha = read_head_sha(root)
        .await
        .ok_or_else(|| WorkspaceError::Git("missing head sha".into()))?;

    for base in [Some(base_sha.as_str()), None] {
        assert!(matches!(
            ops.git_diff(
                root,
                GitDiffQuery {
                    path: Some("exported.txt"),
                    scope: GitDiffScope::Auto,
                    base_sha: base,
                    head_sha: base.map(|_| head_sha.as_str()),
                    ..Default::default()
                },
            )
            .await,
            Err(WorkspaceError::FileAccessDenied(_))
        ));
    }

    let committed_rename = ops
        .git_diff(
            root,
            GitDiffQuery {
                path: Some("after.rs"),
                scope: GitDiffScope::Auto,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(committed_rename.source, GitDiffSource::LastCommit);
    assert!(committed_rename.diff.contains("rename from before.rs"));
    assert!(committed_rename.diff.contains("-    10\n+    20"));
    Ok(())
}

#[tokio::test]
async fn unborn_head_submodule_multi_repo_and_merge_fallback_diffs_work()
-> Result<(), WorkspaceError> {
    let ops = LocalGitOps::with_data_dir(PathBuf::new());

    // 1) 空仓库（unborn HEAD）：同时保留未跟踪文件预览与 AM 文件工作区未暂存改动。
    let unborn_dir = TestDir::new("git-unborn");
    let unborn = unborn_dir.path();
    git(unborn, &["init"]);
    std::fs::write(unborn.join("untracked.md"), "hello unborn\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(unborn.join("am.rs"), "let staged = 1;\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git(unborn, &["add", "am.rs"]);
    std::fs::write(
        unborn.join("am.rs"),
        "let staged = 1;\nlet unstaged_edit = 2;\n",
    )
    .map_err(|e| WorkspaceError::Io(e.to_string()))?;

    let untracked_head = ops
        .git_diff(
            unborn,
            GitDiffQuery {
                path: Some("untracked.md"),
                scope: GitDiffScope::Head,
                ..Default::default()
            },
        )
        .await?;
    assert!(untracked_head.diff.contains("+hello unborn"));
    for scope in [GitDiffScope::Head, GitDiffScope::Unstaged] {
        let all = ops
            .git_diff(
                unborn,
                GitDiffQuery {
                    scope,
                    ..Default::default()
                },
            )
            .await?;
        assert!(all.diff.contains("+hello unborn"));
    }

    let am_auto = ops
        .git_diff(
            unborn,
            GitDiffQuery {
                path: Some("am.rs"),
                scope: GitDiffScope::Auto,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(am_auto.source, GitDiffSource::Head);
    assert!(am_auto.diff.contains("+let staged = 1;"));
    assert!(am_auto.diff.contains("+let unstaged_edit = 2;"));

    // 2) 多仓非 Git 父目录与含 .git 文件的 submodule：从目标文件父目录解析归属 repo_root。
    let parent_dir = TestDir::new("git-multi-submod");
    let multi_root = parent_dir.path().join("multi");
    let child_repo = multi_root.join("svc_a");
    std::fs::create_dir_all(child_repo.join("src"))
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git(&child_repo, &["init"]);
    std::fs::write(child_repo.join("src/lib.rs"), "v1\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(&child_repo, "init child");
    std::fs::write(child_repo.join("src/lib.rs"), "v2_in_child\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;

    let child_diff = ops
        .git_diff(
            &multi_root,
            GitDiffQuery {
                path: Some("svc_a/src/lib.rs"),
                ..Default::default()
            },
        )
        .await?;
    assert!(child_diff.diff.contains("+v2_in_child"));

    let outer = parent_dir.path().join("outer");
    let submod = outer.join("submod");
    let submod_git = outer.join(".git/modules/submod");
    std::fs::create_dir_all(&submod).map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git(&outer, &["init"]);
    std::fs::create_dir_all(outer.join(".git/modules"))
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    let submod_git_str = submod_git.to_string_lossy().into_owned();
    git(&submod, &["init", "--separate-git-dir", &submod_git_str]);
    std::fs::write(submod.join("mod.rs"), "sub_v1\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(&submod, "submod init");
    std::fs::write(submod.join("mod.rs"), "sub_v2\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;

    let submod_diff = ops
        .git_diff(
            &outer,
            GitDiffQuery {
                path: Some("submod/mod.rs"),
                ..Default::default()
            },
        )
        .await?;
    assert!(submod_diff.diff.contains("+sub_v2"));

    // 3) Merge 提交单文件回退：TurnCommit（无 base_sha）与 LastCommit 均补齐 `-m --first-parent`。
    git(&child_repo, &["checkout", "-b", "m_base"]);
    git_commit(&child_repo, "save v2");
    git(&child_repo, &["checkout", "-b", "m_feat"]);
    std::fs::write(child_repo.join("merged_only.txt"), "from_merge_branch\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(&child_repo, "add merged_only");
    git(&child_repo, &["checkout", "m_base"]);
    std::fs::write(child_repo.join("base_only.txt"), "base\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(&child_repo, "add base_only");
    git(
        &child_repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "-c",
            "commit.gpgsign=false",
            "merge",
            "--no-ff",
            "m_feat",
            "-m",
            "merge m_feat",
        ],
    );
    let merge_head = read_head_sha(&child_repo)
        .await
        .ok_or_else(|| WorkspaceError::Git("missing merge sha".into()))?;
    let merge_turn = ops
        .git_diff(
            &child_repo,
            GitDiffQuery {
                path: Some("merged_only.txt"),
                scope: GitDiffScope::Auto,
                head_sha: Some(&merge_head),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(merge_turn.source, GitDiffSource::TurnCommit);
    assert!(merge_turn.diff.contains("+from_merge_branch"));
    Ok(())
}

#[tokio::test]
async fn worktree_truncated_status_fallback_and_turn_commit_base_none_fallback_work()
-> Result<(), WorkspaceError> {
    let dir = TestDir::new("git-worktree-trunc");
    let root = dir.path();
    let separate_data = TestDir::new("git-worktree-data");
    git(root, &["init"]);
    std::fs::create_dir_all(separate_data.join("secrets"))
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(separate_data.join("secrets/hub.key"), "HUB=1\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(root.join("app.rs"), "let v = 1;\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        separate_data.join("secrets/hub.key"),
        root.join("leak.link"),
    )
    .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "init");

    let truncated = || crate::workspace::git::GitOut {
        ok: true,
        truncated: true,
        stdout: "M\0other.rs\0".to_owned(),
        stderr: String::new(),
    };
    // 1) 不与 data_dir 重叠：正常回退无 -M 单路径，同时仍拦截指向 Hub secrets 的软链。
    let spec = super::resolve_worktree_pathspec_from_status(
        root,
        separate_data.path(),
        "app.rs",
        truncated(),
    )
    .await?;
    assert_eq!(
        spec,
        crate::workspace::git_diff_filter::SingleFilePathspec::Single("app.rs".into())
    );
    #[cfg(unix)]
    assert!(matches!(
        super::resolve_worktree_pathspec_from_status(
            root,
            separate_data.path(),
            "leak.link",
            truncated(),
        )
        .await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));

    // 2) 与 data_dir 重叠且截断未命中前缀：主 status 与 staged 复核均必须 fail-closed 拒绝。
    assert!(matches!(
        super::resolve_worktree_pathspec_from_status(root, root, "app.rs", truncated()).await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));
    assert!(matches!(
        super::verify_staged_rename_safety(root, root, "app.rs", truncated()).await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));

    // base_sha = None 且 head_sha 失效时，Auto 必须平滑回退到 LastCommit，而非阻断预览。
    let ops = LocalGitOps::with_data_dir(separate_data.path().to_path_buf());
    let fallback = ops
        .git_diff(
            root,
            GitDiffQuery {
                path: Some("app.rs"),
                scope: GitDiffScope::Auto,
                base_sha: None,
                head_sha: Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(fallback.source, GitDiffSource::LastCommit);
    assert!(fallback.diff.contains("+let v = 1;"));
    Ok(())
}

#[test]
fn untracked_synthetic_diff_keeps_hunk_count_exact_when_truncated() {
    let multi = (0..50)
        .map(|i| format!("line-{i:02}-abcdefghij"))
        .collect::<Vec<_>>()
        .join("\n");
    let (diff, truncated) = super::format_untracked_synthetic_diff("big.txt", &multi, 180);
    assert!(truncated && diff.len() <= 180);
    let body_plus = diff.lines().filter(|l| l.starts_with('+')).count();
    let header_plus = body_plus.saturating_sub(1);
    assert!(
        diff.contains(&format!("@@ -0,0 +1,{header_plus} @@\n")),
        "hunk 行数必须与实际正文行数严格一致: {diff}"
    );

    let one_huge = "中".repeat(200);
    let (single, single_trunc) = super::format_untracked_synthetic_diff("one.txt", &one_huge, 120);
    assert!(single_trunc && single.len() <= 120);
    assert!(single.contains("@@ -0,0 +1,1 @@\n"));
}
