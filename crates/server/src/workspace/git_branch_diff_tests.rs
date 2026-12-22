use std::path::PathBuf;

use crate::workspace::git::LocalGitOps;
use crate::workspace::test_support::{TestDir, git, git_commit};

type TestRes = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn ignore_whitespace_branch_diff_and_dirty_dirs_work() -> TestRes {
    let dir = TestDir::new("branch-diff");
    let root = dir.path();
    std::fs::create_dir_all(root.join("a/b/c/d/e"))?;
    git(root, &["init", "-b", "main"]);
    std::fs::write(
        root.join("a/b/c/d/e/deep.rs"),
        "fn f() {\n  let x = 1;\n}\n",
    )?;
    git_commit(root, "base");

    let ops = LocalGitOps::with_data_dir(PathBuf::new());

    // 在基线分支 main 上优雅降级返回空与说明
    let on_main = ops.git_branch_diff(root, None, None, false).await?;
    assert_eq!(on_main.current_branch.as_deref(), Some("main"));
    assert!(on_main.files.is_empty());
    assert!(on_main.note.is_some());

    // 切到 feature 分支提交两笔改动（含纯空白改动与真实改动）
    git(root, &["checkout", "-b", "feat/demo"]);
    std::fs::write(
        root.join("a/b/c/d/e/deep.rs"),
        "fn f() {\n    let x = 1;\n}\n",
    )?;
    git_commit(root, "indent only");
    std::fs::write(root.join("added.rs"), "pub fn added() {}\n")?;
    git_commit(root, "add file");

    let full = ops.git_branch_diff(root, Some("main"), None, false).await?;
    assert_eq!(full.base_ref.as_deref(), Some("main"));
    assert_eq!(full.current_branch.as_deref(), Some("feat/demo"));
    assert_eq!(full.files.len(), 2);
    assert!(full.diff.contains("let x = 1;"));
    assert!(full.diff.contains("pub fn added()"));

    // 开启 -w 忽略空白后，仅改缩进的 deep.rs 不再产生差异文本
    let ignored_ws = ops
        .git_branch_diff(root, Some("main"), Some("a/b/c/d/e/deep.rs"), true)
        .await?;
    assert!(ignored_ws.diff.trim().is_empty());

    // 未提交纯空白修改：默认有 diff，-w 后为空；同时验证 dirty_dirs 包含全部 5 层祖先目录
    std::fs::write(
        root.join("a/b/c/d/e/deep.rs"),
        "fn f() {\n        let x = 1;\n}\n",
    )?;
    let with_ws = ops
        .git_diff(
            root,
            crate::workspace::GitDiffQuery {
                path: Some("a/b/c/d/e/deep.rs"),
                ..Default::default()
            },
        )
        .await?
        .diff;
    assert!(!with_ws.trim().is_empty());
    let without_ws = ops
        .git_diff(
            root,
            crate::workspace::GitDiffQuery {
                path: Some("a/b/c/d/e/deep.rs"),
                ignore_whitespace: true,
                ..Default::default()
            },
        )
        .await?
        .diff;
    assert!(without_ws.trim().is_empty());

    let graph = ops.git_graph(root, 20, None, None).await?;
    for expected in ["a", "a/b", "a/b/c", "a/b/c/d", "a/b/c/d/e"] {
        assert!(
            graph.dirty_dirs.iter().any(|d| d == expected),
            "dirty_dirs 缺少 {expected}: {:?}",
            graph.dirty_dirs
        );
    }
    Ok(())
}
