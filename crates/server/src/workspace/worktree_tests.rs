use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use super::{
    create_worktree, list_worktrees, prune_worktrees, remove_worktree, sanitize_branch_and_slug,
};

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

fn init_repo() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("mesh-wt-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root)?;
    git(&root, &["init", "-b", "main"]);
    std::fs::write(root.join("README.md"), "# demo\n")?;
    git(&root, &["add", "."]);
    git(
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
    );
    Ok(root)
}

#[test]
fn sanitize_branch_blocks_traversal_and_bad_refs() {
    for bad in [
        "../escape",
        "feat/../bad",
        "-dash",
        "/leading",
        "bad.lock",
        "a:b",
    ] {
        assert!(sanitize_branch_and_slug(Some(bad)).is_err(), "应拒绝 {bad}");
    }
    let (branch, slug) = sanitize_branch_and_slug(Some("feat/my-task")).expect("valid");
    assert_eq!(branch, "feat/my-task");
    assert_eq!(slug, "feat-my-task");
}

#[tokio::test]
async fn create_list_protect_dirty_and_prune_managed_worktrees() -> TestRes {
    let repo = init_repo()?;
    let canon_repo = std::fs::canonicalize(&repo)?;

    let wt_clean = create_worktree(&canon_repo, Some("wt/clean"), None).await?;
    assert!(wt_clean.is_managed);
    assert!(!wt_clean.is_main);
    assert!(!wt_clean.dirty);
    assert!(Path::new(&wt_clean.path).starts_with(canon_repo.join(".meshagent-worktrees")));

    // 创建受管目录后主仓库 git status 应保持干净（已自动写入 info/exclude）。
    let status = StdCommand::new("git")
        .arg("-C")
        .arg(&canon_repo)
        .args(["status", "--porcelain"])
        .output()?;
    assert!(String::from_utf8_lossy(&status.stdout).trim().is_empty());

    let wt_dirty = create_worktree(&canon_repo, Some("wt/dirty"), None).await?;
    std::fs::write(Path::new(&wt_dirty.path).join("wip.txt"), "uncommitted\n")?;

    // 1) 拒删主仓库与外部非受管路径
    let (rm_main, reason) =
        remove_worktree(&canon_repo, &canon_repo.to_string_lossy(), &[]).await?;
    assert!(!rm_main);
    assert!(reason.is_some());
    assert!(remove_worktree(&canon_repo, "/tmp", &[]).await.is_err());

    // 2) 活跃会话引用时拒删
    let (rm_busy, _) = remove_worktree(
        &canon_repo,
        &wt_clean.path,
        std::slice::from_ref(&wt_clean.path),
    )
    .await?;
    assert!(!rm_busy);

    // 3) 有未提交改动时拒删
    let (rm_dirty, reason_dirty) = remove_worktree(&canon_repo, &wt_dirty.path, &[]).await?;
    assert!(!rm_dirty);
    assert!(reason_dirty.unwrap_or_default().contains("未提交"));

    let listed = list_worktrees(&canon_repo, std::slice::from_ref(&wt_dirty.path)).await?;
    assert_eq!(listed.len(), 3);
    assert!(
        listed
            .iter()
            .any(|w| w.path == wt_dirty.path && w.dirty && w.active_sessions == 1)
    );

    // 4) Prune 自动清理干净孤儿 Worktree，跳过脏 Worktree
    let (removed, skipped) = prune_worktrees(&canon_repo, &[]).await?;
    assert_eq!(removed, vec![wt_clean.path.clone()]);
    assert_eq!(skipped.len(), 1);
    assert!(!Path::new(&wt_clean.path).exists());
    assert!(Path::new(&wt_dirty.path).exists());

    // 清理测试脏目录
    git(
        &canon_repo,
        &["worktree", "remove", "--force", &wt_dirty.path],
    );
    let _ = std::fs::remove_dir_all(&repo);
    Ok(())
}
