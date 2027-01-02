use super::*;
use crate::workspace::test_support::{TestDir, git, git_commit, init_git_repo};

type TestRes = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn auto_detects_forked_branch_and_combines_committed_worktree_and_untracked() -> TestRes {
    let dir = init_git_repo("git-branch-diff-fork", Some("main"));
    let root = dir.path();
    let data = TestDir::new("git-branch-diff-data");

    std::fs::write(root.join("base.txt"), "line1\nline2\n")?;
    git_commit(root, "init on main");

    // 切出 release/v2 并推进一笔，再从 release/v2 切出 feat/work（检验优先识别真实切出分支而非死猜 main）。
    git(root, &["checkout", "-b", "release/v2"]);
    std::fs::write(root.join("release.txt"), "v2\n")?;
    git_commit(root, "release v2");

    git(root, &["checkout", "-b", "feat/work"]);
    std::fs::write(root.join("base.txt"), "line1\ncommitted\n")?;
    std::fs::write(root.join("added.rs"), "fn hi() {}\n")?;
    git_commit(root, "feat commit 1");

    // 叠加暂存改动、未暂存改动与未跟踪新文件，验证切出点至当前工作区全量净改动。
    std::fs::write(root.join("base.txt"), "line1\ncommitted\nworktree_edit\n")?;
    std::fs::write(root.join("staged.txt"), "hello\nworld\n")?;
    git(root, &["add", "staged.txt"]);
    std::fs::write(root.join("untracked.md"), "draft 1\ndraft 2\n")?;

    git(root, &["branch", "copy"]);
    std::fs::write(root.join("empty"), "")?;
    std::fs::write(root.join("large"), "x\n".repeat(150000))?;
    let manual = load_git_branch_diff(root, data.path(), Some("release/v2"), None, false).await?;
    for (path, lines) in [("empty", 0), ("large", 150000)] {
        assert_eq!(
            manual
                .files
                .iter()
                .find(|f| f.path == path)
                .unwrap()
                .additions,
            lines
        );
    }
    std::fs::remove_file(root.join("large"))?;

    let summary = load_git_branch_diff(root, data.path(), None, None, false).await?;
    assert_eq!(summary.current_branch.as_deref(), Some("feat/work"));
    assert_eq!(summary.base_ref.as_deref(), Some("release/v2"));
    assert_eq!(summary.commit_count, 1);
    assert!(summary.diff.is_empty(), "摘要模式不返回大体积正文");
    let paths: Vec<&str> = summary.files.iter().map(|f| f.path.as_str()).collect();
    assert!(paths.contains(&"base.txt"));
    assert!(paths.contains(&"added.rs"));
    assert!(paths.contains(&"staged.txt"));
    assert!(paths.contains(&"untracked.md"));
    assert!(
        !paths.contains(&"release.txt"),
        "切出分支已有的文件不应算入当前分支净改动"
    );
    let untracked_entry = summary
        .files
        .iter()
        .find(|f| f.path == "untracked.md")
        .ok_or("缺少未跟踪文件条目")?;
    assert_eq!(untracked_entry.status, "?");
    assert_eq!(untracked_entry.additions, 2);

    // 单文件净 diff 同时包含已提交 + 工作区改动，未跟踪文件可生成合成 diff。
    let single = load_git_branch_diff(root, data.path(), None, Some("base.txt"), false).await?;
    assert!(single.diff.contains("+committed"));
    assert!(single.diff.contains("+worktree_edit"));

    let single_untracked =
        load_git_branch_diff(root, data.path(), None, Some("untracked.md"), false).await?;
    assert!(single_untracked.diff.contains("+draft 1"));
    assert!(single_untracked.diff.contains("+draft 2"));

    std::fs::write(root.join("aaa.bin"), [0, 1, 2])?;
    // 全量净 diff（include_diff = true）同时包含跟踪文件与未跟踪新文件。
    let full = load_git_branch_diff(root, data.path(), None, None, true).await?;
    assert!(full.diff.contains("+worktree_edit"));
    assert!(full.diff.contains("+draft 1"));

    // 手动切换基线到 main 时，release.txt 也会纳入总体净改动且 commit_count 为 2。
    let vs_main = load_git_branch_diff(root, data.path(), Some("main"), None, false).await?;
    assert_eq!(vs_main.base_ref.as_deref(), Some("main"));
    assert_eq!(vs_main.commit_count, 2);
    assert!(vs_main.files.iter().any(|f| f.path == "release.txt"));
    Ok(())
}

#[tokio::test]
async fn nearest_ancestor_ignores_child_branch_when_reflog_absent() -> TestRes {
    let dir = init_git_repo("git-branch-diff-nearest", Some("main"));
    let root = dir.path();
    let data = TestDir::new("git-branch-diff-nearest-data");

    std::fs::write(root.join("a.txt"), "1\n")?;
    git_commit(root, "main init");

    git(root, &["checkout", "-b", "feat/parent"]);
    std::fs::write(root.join("p.txt"), "p\n")?;
    git_commit(root, "parent commit");

    // 创建子分支后再切回 feat/parent，并清空 feat/parent reflog 迫使走最近祖先探测。
    git(root, &["checkout", "-b", "feat/child"]);
    std::fs::write(root.join("c.txt"), "c\n")?;
    git_commit(root, "child commit");

    git(root, &["checkout", "feat/parent"]);
    let reflog_path = root.join(".git/logs/refs/heads/feat/parent");
    if reflog_path.exists() {
        std::fs::remove_file(reflog_path)?;
    }

    let res = load_git_branch_diff(root, data.path(), None, None, false).await?;
    assert_eq!(
        res.base_ref.as_deref(),
        Some("main"),
        "不得把当前分支的下游子分支 feat/child 误判为基线"
    );
    assert_eq!(res.commit_count, 1);
    Ok(())
}

#[tokio::test]
async fn rejects_bad_ref_and_protects_hub_sensitive_files() -> TestRes {
    let dir = init_git_repo("git-branch-diff-sec", Some("main"));
    let root = dir.path();
    let secret_dir = root.join("hubdata");
    std::fs::create_dir_all(secret_dir.join("secrets"))?;
    std::fs::create_dir_all(secret_dir.join("runtime/bg-tokens"))?;

    std::fs::write(root.join("app.rs"), "fn a() {}\n")?;
    std::fs::write(secret_dir.join("secrets/hub.key"), "SUPER_SECRET_KEY\n")?;
    git_commit(root, "init");

    git(root, &["checkout", "-b", "feat/sec"]);
    std::fs::write(root.join("app.rs"), "fn b() {}\n")?;
    std::fs::write(secret_dir.join("secrets/hub.key"), "ROTATED_SECRET\n")?;
    std::fs::write(
        secret_dir.join("runtime/bg-tokens/extra.token"),
        "UNTRACKED_SECRET\n",
    )?;

    // 选项注入基线名必须报错拒绝。
    assert!(
        load_git_branch_diff(root, &secret_dir, Some("--exec=id"), None, false)
            .await
            .is_err()
    );

    // Hub 私有目录文件不得出现在清单或全量 diff 中，单文件请求必须显式拒绝。
    let summary = load_git_branch_diff(root, &secret_dir, Some("main"), None, false).await?;
    assert!(summary.files.iter().all(|f| !f.path.contains("hubdata")));
    assert!(summary.files.iter().any(|f| f.path == "app.rs"));

    let full = load_git_branch_diff(root, &secret_dir, Some("main"), None, true).await?;
    assert!(!full.diff.contains("ROTATED_SECRET"));
    assert!(!full.diff.contains("UNTRACKED_SECRET"));
    assert!(full.diff.contains("fn b()"));

    assert!(
        load_git_branch_diff(
            root,
            &secret_dir,
            Some("main"),
            Some("hubdata/secrets/hub.key"),
            false
        )
        .await
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn single_file_diffs_return_full_context_and_fallback_when_oversized() -> TestRes {
    let dir = init_git_repo("git-full-ctx-diff", Some("main"));
    let root = dir.path();
    let data = TestDir::new("git-full-ctx-data");
    let ops = crate::workspace::git::LocalGitOps::with_data_dir(data.path().to_path_buf());

    // 1) 常规 120 行文件仅改动中间第 60 行：提交详情、工作区未暂存、已暂存与分支单文件 Diff 均返回完整上下文（含首行与末行）。
    let make_body = |mid: &str| {
        (1..=120)
            .map(|i| {
                if i == 60 {
                    mid.to_owned()
                } else {
                    format!("line_{i:03} = {i};")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    };
    std::fs::write(root.join("big.py"), make_body("line_060 = 'base';"))?;
    git_commit(root, "base");

    git(root, &["checkout", "-b", "feat/full-ctx"]);
    std::fs::write(root.join("big.py"), make_body("line_060 = 'committed';"))?;
    git_commit(root, "edit line 60");
    let commit_sha = run_git_stdout(root, &["rev-parse", "HEAD"]).await?;
    let commit_sha = commit_sha.trim();

    let commit_detail = ops
        .git_commit_detail(root, commit_sha, Some("big.py"))
        .await?;
    assert!(!commit_detail.truncated);
    assert!(commit_detail.diff.contains(" line_001 = 1;"));
    assert!(commit_detail.diff.contains("+line_060 = 'committed';"));
    assert!(commit_detail.diff.contains(" line_120 = 120;"));

    std::fs::write(root.join("big.py"), make_body("line_060 = 'staged';"))?;
    git(root, &["add", "big.py"]);
    let staged = ops
        .git_diff(
            root,
            crate::workspace::traits::GitDiffQuery {
                path: Some("big.py"),
                scope: mesh_protocol::GitDiffScope::Staged,
                ..Default::default()
            },
        )
        .await?;
    assert!(staged.diff.contains(" line_001 = 1;"));
    assert!(staged.diff.contains("+line_060 = 'staged';"));
    assert!(staged.diff.contains(" line_120 = 120;"));

    std::fs::write(root.join("big.py"), make_body("line_060 = 'worktree';"))?;
    let unstaged = ops
        .git_diff(
            root,
            crate::workspace::traits::GitDiffQuery {
                path: Some("big.py"),
                scope: mesh_protocol::GitDiffScope::Unstaged,
                ..Default::default()
            },
        )
        .await?;
    assert!(unstaged.diff.contains(" line_001 = 1;"));
    assert!(unstaged.diff.contains("+line_060 = 'worktree';"));
    assert!(unstaged.diff.contains(" line_120 = 120;"));

    let branch =
        load_git_branch_diff(root, data.path(), Some("main"), Some("big.py"), false).await?;
    assert!(branch.diff.contains(" line_001 = 1;"));
    assert!(branch.diff.contains("+line_060 = 'worktree';"));
    assert!(branch.diff.contains(" line_120 = 120;"));

    // 2) 超 1 MiB 文件仅改动最末尾一行：全上下文超限时自动降级为标准上下文 Diff，末尾改动完整保留绝不丢失。
    let pad_line = "x".repeat(100);
    let mut huge = String::with_capacity(1_200_000);
    for i in 0..11_500 {
        huge.push_str(&format!("{i:05}:{pad_line}\n"));
    }
    let mut huge_v2 = huge.clone();
    huge.push_str("TAIL_OLD_MARKER\n");
    huge_v2.push_str("TAIL_NEW_MARKER\n");
    std::fs::write(root.join("huge.txt"), &huge)?;
    git_commit(root, "seed huge");
    std::fs::write(root.join("huge.txt"), &huge_v2)?;
    git_commit(root, "edit huge tail");
    let huge_sha = run_git_stdout(root, &["rev-parse", "HEAD"]).await?;
    let huge_detail = ops
        .git_commit_detail(root, huge_sha.trim(), Some("huge.txt"))
        .await?;
    assert!(!huge_detail.truncated);
    assert!(huge_detail.diff.contains("-TAIL_OLD_MARKER"));
    assert!(huge_detail.diff.contains("+TAIL_NEW_MARKER"));
    assert!(
        !huge_detail.diff.contains("00000:"),
        "超 1 MiB 文件应自动回退标准上下文，不截断末尾改动"
    );

    // 3) 回退后其余行按版本分段读取：提交、暂存区各读各的内容，行号与差异一致。
    git(root, &["add", "huge.txt"]);
    std::fs::write(root.join("huge.txt"), "磁盘上又改过\n")?;
    let parent = format!("{}^", huge_sha.trim());
    let parent = run_git_stdout(root, &["rev-parse", &parent]).await?;
    for (rev, tail) in [
        (parent.trim(), "TAIL_OLD_MARKER"),
        (huge_sha.trim(), "TAIL_NEW_MARKER"),
        ("", "TAIL_NEW_MARKER"),
    ] {
        let head = ops.git_file_lines(root, "huge.txt", true, rev, 1).await?;
        assert_eq!(head.total, 11_501);
        assert!(head.lines[0].starts_with("00000:"));
        let last = ops
            .git_file_lines(root, "huge.txt", true, rev, 11_500)
            .await?;
        assert_eq!(last.lines.len(), 2);
        assert_eq!(last.lines[1], tail);
    }
    assert!(
        ops.git_file_lines(root, "missing.txt", true, "", 1)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn first_turn_spans_all_commits_from_empty_tree() -> TestRes {
    use crate::workspace::{
        GitDiffQuery,
        git::{LocalGitOps, read_head_sha, turn_base_sha},
    };
    let dir = TestDir::new("initial-turn");
    let root = dir.path();
    git(root, &["init"]);
    let start = turn_base_sha(root).await;
    std::fs::write(root.join("x"), "one")?;
    git_commit(root, "first");
    std::fs::write(root.join("x"), "two")?;
    git_commit(root, "second");
    let end = read_head_sha(root).await;
    let result = LocalGitOps::with_data_dir(Path::new("").into())
        .git_diff(
            root,
            GitDiffQuery {
                path: Some("x"),
                scope: mesh_protocol::GitDiffScope::Turn,
                base_sha: start.as_deref(),
                head_sha: end.as_deref(),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(result.commit.map(|c| c.commit_count), Some(2));
    assert!(result.diff.contains("+two") && !result.diff.contains("-one"));
    Ok(())
}
