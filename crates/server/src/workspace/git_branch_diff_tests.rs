use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use crate::workspace::git::LocalGitOps;
use crate::workspace::traits::GitOps;

type TestRes = Result<(), Box<dyn std::error::Error>>;

fn git(dir: &Path, args: &[&str]) {
    let out = StdCommand::new("git")
        .args(["-c", "core.fsmonitor=false"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} 失败: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn commit(dir: &Path, msg: &str) {
    git(dir, &["add", "-A"]);
    git(
        dir,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            msg,
        ],
    );
}

#[tokio::test]
async fn ignore_whitespace_branch_diff_and_dirty_dirs_work() -> TestRes {
    let root = std::env::temp_dir().join(format!("mesh-branch-diff-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("a/b/c/d/e"))?;
    git(&root, &["init", "-b", "main"]);
    std::fs::write(
        root.join("a/b/c/d/e/deep.rs"),
        "fn f() {\n  let x = 1;\n}\n",
    )?;
    commit(&root, "base");

    let ops = LocalGitOps::with_data_dir(PathBuf::new());

    // 在基线分支 main 上优雅降级返回空与说明
    let on_main = ops.git_branch_diff(&root, None, None, false).await?;
    assert_eq!(on_main.current_branch.as_deref(), Some("main"));
    assert!(on_main.files.is_empty());
    assert!(on_main.note.is_some());

    // 切到 feature 分支提交两笔改动（含纯空白改动与真实改动）
    git(&root, &["checkout", "-b", "feat/demo"]);
    std::fs::write(
        root.join("a/b/c/d/e/deep.rs"),
        "fn f() {\n    let x = 1;\n}\n",
    )?;
    commit(&root, "indent only");
    std::fs::write(root.join("added.rs"), "pub fn added() {}\n")?;
    commit(&root, "add file");

    let full = ops
        .git_branch_diff(&root, Some("main"), None, false)
        .await?;
    assert_eq!(full.base_ref.as_deref(), Some("main"));
    assert_eq!(full.current_branch.as_deref(), Some("feat/demo"));
    assert_eq!(full.files.len(), 2);
    assert!(full.diff.contains("let x = 1;"));
    assert!(full.diff.contains("pub fn added()"));

    // 开启 -w 忽略空白后，仅改缩进的 deep.rs 不再产生差异文本
    let ignored_ws = ops
        .git_branch_diff(&root, Some("main"), Some("a/b/c/d/e/deep.rs"), true)
        .await?;
    assert!(ignored_ws.diff.trim().is_empty());

    // 未提交纯空白修改：默认有 diff，-w 后为空；同时验证 dirty_dirs 包含全部 5 层祖先目录
    std::fs::write(
        root.join("a/b/c/d/e/deep.rs"),
        "fn f() {\n        let x = 1;\n}\n",
    )?;
    let (with_ws, _) = ops
        .git_diff(&root, Some("a/b/c/d/e/deep.rs"), false, false)
        .await?;
    assert!(!with_ws.trim().is_empty());
    let (without_ws, _) = ops
        .git_diff(&root, Some("a/b/c/d/e/deep.rs"), false, true)
        .await?;
    assert!(without_ws.trim().is_empty());

    let graph = ops.git_graph(&root, 20, None, None).await?;
    assert!(graph.repo_root.is_some());
    for expected in ["a", "a/b", "a/b/c", "a/b/c/d", "a/b/c/d/e"] {
        assert!(
            graph.dirty_dirs.iter().any(|d| d == expected),
            "dirty_dirs 缺少 {expected}: {:?}",
            graph.dirty_dirs
        );
    }

    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}
