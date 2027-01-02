use super::*;
use crate::workspace::test_support::{git, git_commit, git_commit_staged, init_git_repo};

#[tokio::test]
async fn merge_commit_detail_returns_files_and_diff_including_single_file_query()
-> Result<(), WorkspaceError> {
    let dir = init_git_repo("git-merge", Some("main"));
    let root = dir.path();

    git(root, &["checkout", "-b", "feat"]);
    std::fs::write(root.join("feature.txt"), "alpha\nbeta\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(root.join("README.md"), "hello\nfrom feat\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "feat commit");

    git(root, &["checkout", "main"]);
    std::fs::write(root.join("main_only.txt"), "main\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "main commit");

    git(root, &["merge", "--no-ff", "feat", "-m", "merge feat"]);
    let merge_sha = run_git(root, &["rev-parse", "HEAD"]).await?;
    let merge_sha = merge_sha.trim();

    let data_dir = Path::new("");
    let detail = load_git_commit_detail(root, data_dir, merge_sha, None).await?;
    assert!(
        detail
            .files
            .iter()
            .any(|f| f.path == "feature.txt" && f.status == "A" && f.additions == 2)
    );
    assert!(
        detail
            .files
            .iter()
            .any(|f| f.path == "README.md" && f.status == "M" && f.additions == 1)
    );
    // 不传 path 时仅返回元信息与变更文件统计，避免点开提交立即下载全量 Patch
    assert!(detail.diff.is_empty());

    let single = load_git_commit_detail(root, data_dir, merge_sha, Some("feature.txt")).await?;
    assert!(
        single
            .diff
            .contains("diff --git a/feature.txt b/feature.txt")
    );
    assert!(single.diff.contains("+alpha"));
    assert!(!single.diff.contains("from feat"));

    let readme = load_git_commit_detail(root, data_dir, merge_sha, Some("README.md")).await?;
    assert!(readme.diff.contains("+from feat"));
    assert!(!readme.diff.contains("+alpha"));
    Ok(())
}

#[tokio::test]
async fn detached_head_does_not_emit_pseudo_branch_entry() -> Result<(), WorkspaceError> {
    let dir = init_git_repo("git-detached", Some("main"));
    let root = dir.path();
    git(root, &["checkout", "--detach", "HEAD"]);

    let graph = load_git_graph(root, Path::new(""), 20, None, None, None).await?;
    assert_eq!(graph.current_branch, None);
    assert_eq!(graph.branches.len(), 1);
    assert_eq!(graph.branches[0].name, "main");
    assert!(!graph.branches[0].current);
    assert!(
        graph
            .branches
            .iter()
            .all(|b| validate_ref_name(&b.name).is_ok())
    );
    Ok(())
}

#[tokio::test]
async fn single_file_commit_detail_blocks_hub_internal_rename_preserves_rename_patch_and_resolves_subdir()
-> Result<(), WorkspaceError> {
    let dir = init_git_repo("git-commit-rename", Some("main"));
    let root = dir.path();
    let sub = root.join("packages/core");
    std::fs::create_dir_all(&sub).map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::create_dir_all(root.join("secrets")).map_err(|e| WorkspaceError::Io(e.to_string()))?;

    std::fs::write(
        root.join("secrets/hub.key"),
        "HUB_SECRET=top_secret_line_1\nPORT=5432\n",
    )
    .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(
        sub.join("old_mod.rs"),
        "pub fn one() -> i32 {\n    1\n}\npub fn keep() -> i32 {\n    42\n}\n",
    )
    .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "seed hub secret and old_mod");

    // 提交 1：将 Hub 内部 secrets/hub.key 重命名为 safe_config.txt，同时将 packages/core/old_mod.rs 重命名为 new_mod.rs 并微调一行。
    git(root, &["mv", "secrets/hub.key", "safe_config.txt"]);
    git(
        root,
        &["mv", "packages/core/old_mod.rs", "packages/core/new_mod.rs"],
    );
    std::fs::write(
        sub.join("new_mod.rs"),
        "pub fn one() -> i32 {\n    2\n}\npub fn keep() -> i32 {\n    42\n}\n",
    )
    .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git(root, &["add", "packages/core/new_mod.rs"]);
    git_commit_staged(root, "rename hub secret and old_mod");
    let sha_out = run_git(root, &["rev-parse", "HEAD"]).await?;
    let sha = sha_out.trim();

    // 1) 单文件查询 Hub 内部文件重命名后的新路径必须直接返回 FileAccessDenied，绝不能退化成新增文件泄漏。
    assert!(matches!(
        load_git_commit_detail(root, root, sha, Some("safe_config.txt")).await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));

    // 2) 普通重命名单文件查询在子目录会话下使用清单的仓库根相对路径，且返回增量 rename 补丁。
    for query_path in ["packages/core/old_mod.rs", "packages/core/new_mod.rs"] {
        let detail = load_git_commit_detail(&sub, root, sha, Some(query_path)).await?;
        assert!(
            detail.diff.contains("rename from packages/core/old_mod.rs"),
            "应保留真实 rename 补丁: {}",
            detail.diff
        );
        assert!(detail.diff.contains("rename to packages/core/new_mod.rs"));
        assert!(detail.diff.contains("-    1\n+    2"));
    }
    Ok(())
}

#[tokio::test]
async fn git_graph_excludes_stash_commits_and_tolerates_deleted_branch_bad_revision()
-> Result<(), WorkspaceError> {
    let dir = init_git_repo("git-stash-badrev", Some("main"));
    let root = dir.path();

    // 制造一条 stash 提交，默认全分支图不得混入 refs/stash 内部节点。
    std::fs::write(root.join("README.md"), "stashed secret WIP\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "stash",
            "push",
            "-m",
            "stash_only_marker_xyz",
        ],
    );

    let all_graph = load_git_graph(root, Path::new(""), 50, None, None, None).await?;
    assert!(!all_graph.commits.is_empty(), "正常分支提交仍应正常返回");
    assert!(
        all_graph
            .commits
            .iter()
            .all(|c| !c.message.contains("stash_only_marker_xyz")),
        "默认提交图应排除 refs/stash: {:?}",
        all_graph.commits
    );

    // 筛选已删除或尚未提交的分支（触发 `bad revision`）应平滑返回空提交列表而非整页报错。
    let deleted_branch_graph = load_git_graph(
        root,
        Path::new(""),
        50,
        Some("deleted-feature-branch"),
        None,
        None,
    )
    .await?;
    assert!(deleted_branch_graph.commits.is_empty());
    assert!(!deleted_branch_graph.branches.is_empty());
    Ok(())
}

#[tokio::test]
async fn truncated_commit_name_status_falls_back_to_single_path_and_blocks_sensitive()
-> Result<(), WorkspaceError> {
    let dir = init_git_repo("git-trunc-fallback", Some("main"));
    let root = dir.path();
    let separate_data = crate::workspace::test_support::TestDir::new("git-trunc-data");
    std::fs::create_dir_all(separate_data.join("secrets"))
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(separate_data.join("secrets/hub.key"), "HUB_KEY=1\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(root.join("a.txt"), "alpha\n").map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(root.join("tail.rs"), "pub fn tail_ok() {}\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        separate_data.join("secrets/hub.key"),
        root.join("leak.link"),
    )
    .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "seed files");
    let sha = run_git(root, &["rev-parse", "HEAD"]).await?;
    let sha = sha.trim();

    let truncated_status = || GitOut {
        ok: true,
        truncated: true,
        stdout: "A\0a.txt\0".to_owned(),
        stderr: String::new(),
    };
    // 1) 仓库不与 data_dir 重叠：回退无 -M 单路径 diff 正常返回，同时仍拦截指向 Hub secrets 的软链。
    let res = load_commit_single_file_diff_inner(
        root,
        separate_data.path(),
        sha,
        truncated_status(),
        vec!["tail.rs".to_owned()],
    )
    .await?
    .ok_or_else(|| WorkspaceError::Git("回退单路径 diff 应命中 tail.rs".into()))?;
    assert!(res.0.contains("+pub fn tail_ok() {}"));

    #[cfg(unix)]
    assert!(matches!(
        load_commit_single_file_diff_inner(
            root,
            separate_data.path(),
            sha,
            truncated_status(),
            vec!["leak.link".to_owned()],
        )
        .await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));

    // 2) 仓库与 data_dir 重叠且 --name-status 截断未命中前缀：必须 fail-closed 拒绝，防止尾部敏感重命名漏过。
    assert!(matches!(
        load_commit_single_file_diff_inner(
            root,
            root,
            sha,
            truncated_status(),
            vec!["tail.rs".to_owned()],
        )
        .await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));
    Ok(())
}

#[tokio::test]
async fn subdir_commit_detail_round_trips_root_same_name_file() -> Result<(), WorkspaceError> {
    let dir = init_git_repo("git-sub-same", Some("main"));
    let root = dir.path();
    let sub = root.join("sub");
    std::fs::create_dir_all(&sub).map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(root.join("same.txt"), "root v1\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(sub.join("same.txt"), "sub v1\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "seed both same.txt");

    // 仅修改根目录 same.txt，未修改 sub/same.txt。
    std::fs::write(root.join("same.txt"), "root v2\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "edit root only");
    let sha = run_git(root, &["rev-parse", "HEAD"]).await?;
    let sha = sha.trim();

    let listed = load_git_commit_detail(&sub, Path::new(""), sha, None).await?;
    let detail =
        load_git_commit_detail(&sub, Path::new(""), sha, Some(&listed.files[0].path)).await?;
    assert!(detail.diff.contains("+root v2"));
    // 安全非规范相对路径（./ 与 //）应归一化命中根文件 diff。
    let normalized = load_git_commit_detail(root, Path::new(""), sha, Some("./same.txt")).await?;
    assert!(normalized.diff.contains("+root v2"));
    Ok(())
}

#[tokio::test]
async fn git_graph_hardens_refs_stash_search_unborn_comma_and_conflicts()
-> Result<(), WorkspaceError> {
    // 1) 空仓库（unborn HEAD）回退 symbolic-ref 返回当前分支名。
    let empty = crate::workspace::test_support::TestDir::new("git-unborn");
    git(empty.path(), &["init", "-b", "main"]);
    let empty_graph = load_git_graph(empty.path(), Path::new(""), 10, None, None, None).await?;
    assert_eq!(empty_graph.current_branch.as_deref(), Some("main"));

    // 2) 非法 ref/revspec 与 refs/stash 必须被 validate_ref_name 拒绝。
    for bad in [
        "refs/stash",
        "refs/stash/0",
        "stash",
        "HEAD^@",
        "HEAD^!",
        "HEAD^-",
        "HEAD:seed.txt",
        "main@{0}",
    ] {
        assert!(validate_ref_name(bad).is_err(), "必须拒绝非法引用: {bad}");
    }

    // 3) 含 \0 的 search 返回 InvalidPath 而非泄漏内部命令行。
    let dir = init_git_repo("git-graph-hardening", Some("main"));
    let root = dir.path();
    assert!(matches!(
        load_git_graph(root, Path::new(""), 10, None, Some("foo\0bar"), None).await,
        Err(WorkspaceError::InvalidPath(_))
    ));

    // 4) 含逗号的分支名与标签名不被截断。
    git(root, &["checkout", "-b", "feat,v1"]);
    git(root, &["tag", "v1,rc1"]);
    std::fs::write(root.join("comma.txt"), "ok\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "comma ref commit");
    let graph = load_git_graph(root, Path::new(""), 10, None, None, None).await?;
    let head = graph.commits.first().expect("应存在提交");
    assert!(
        head.refs.iter().any(|r| r == "feat,v1"),
        "分支名 feat,v1 不应被逗号截断: {:?}",
        head.refs
    );

    // 5) 默认全分支 SHA 搜索不得泄露私有 refs/stash 提交。
    std::fs::write(root.join("comma.txt"), "stash secret\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "stash",
            "push",
            "-m",
            "hidden_stash_sha_test",
        ],
    );
    let stash_sha = run_git(root, &["rev-parse", "refs/stash"]).await?;
    let stash_prefix = &stash_sha.trim()[..8];
    let searched = load_git_graph(root, Path::new(""), 10, None, Some(stash_prefix), None).await?;
    assert!(
        searched.commits.is_empty(),
        "SHA 前缀搜索不得泄露私有 stash 提交: {:?}",
        searched.commits
    );

    // 6) parse_status_files_z 将冲突态归一为单条 "C"。
    let paths = crate::workspace::git_diff_filter::RepoPaths::new(root, Path::new(""));
    let conflict = parse_status_files_z("UU a.txt\0AA b.txt\0DU c.txt\0UD d.txt\0", &paths);
    assert_eq!(conflict.len(), 4);
    assert!(conflict.iter().all(|f| f.status == "C" && !f.staged));
    Ok(())
}

#[tokio::test]
async fn monorepo_same_name_nested_subdir_commit_detail_resolves_without_false_short_circuit()
-> Result<(), WorkspaceError> {
    let dir = init_git_repo("git-monorepo-nested", Some("main"));
    let root = dir.path();
    let pkg = root.join("packages/app");
    let nested = pkg.join("packages/app");
    std::fs::create_dir_all(&nested).map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(pkg.join("same.rs"), "pub fn outer() -> i32 { 1 }\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(nested.join("same.rs"), "pub fn inner() -> i32 { 1 }\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "seed nested same.rs");

    // 提交 1：仅修改 outer (packages/app/same.rs)，nested (packages/app/packages/app/same.rs) 未修改。
    std::fs::write(pkg.join("same.rs"), "pub fn outer() -> i32 { 2 }\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "edit outer same.rs");
    let sha1 = run_git(root, &["rev-parse", "HEAD"]).await?;
    let sha1 = sha1.trim();

    let outer_repo =
        load_git_commit_detail(&pkg, Path::new(""), sha1, Some("packages/app/same.rs")).await?;
    assert!(outer_repo.diff.contains("+pub fn outer() -> i32 { 2 }"));
    let outer_ws = load_git_commit_detail(&pkg, Path::new(""), sha1, Some("same.rs")).await?;
    assert!(outer_ws.diff.is_empty());

    // 提交 2：仅修改 inner (packages/app/packages/app/same.rs)，outer 未修改。
    std::fs::write(nested.join("same.rs"), "pub fn inner() -> i32 { 2 }\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "edit inner same.rs");
    let sha2 = run_git(root, &["rev-parse", "HEAD"]).await?;
    let sha2 = sha2.trim();

    let inner_ws = load_git_commit_detail(
        &pkg,
        Path::new(""),
        sha2,
        Some("packages/app/packages/app/same.rs"),
    )
    .await?;
    assert!(inner_ws.diff.contains("+pub fn inner() -> i32 { 2 }"));
    Ok(())
}

#[tokio::test]
async fn load_git_graph_rejects_overlong_search_query() {
    let dir = init_git_repo("git-search-cap", Some("main"));
    let over = "x".repeat(513);
    assert!(matches!(
        load_git_graph(dir.path(), Path::new(""), 10, None, Some(&over), None).await,
        Err(WorkspaceError::InvalidPath(_))
    ));
}

#[tokio::test]
async fn truncated_commit_reads_only_requested_repo_path() -> Result<(), WorkspaceError> {
    let dir = init_git_repo("git-trunc-first-cand", Some("main"));
    let root = dir.path();
    let separate_data = crate::workspace::test_support::TestDir::new("git-trunc-fc-data");
    std::fs::create_dir_all(root.join("packages/app"))
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(root.join("packages/app/same.rs"), "pub fn sub() { 1 }\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(root.join("same.rs"), "pub fn root() { 1 }\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "seed");

    // 仅修改根目录 same.rs，packages/app/same.rs 仍存在于提交中但未变更。
    std::fs::write(root.join("same.rs"), "pub fn root() { 2 }\n")
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "edit root only");
    let sha = run_git(root, &["rev-parse", "HEAD"]).await?;
    let sha = sha.trim();

    let truncated_status = || GitOut {
        ok: true,
        truncated: true,
        stdout: "A\0a.txt\0".to_owned(),
        stderr: String::new(),
    };
    let res = load_commit_single_file_diff_inner(
        root,
        separate_data.path(),
        sha,
        truncated_status(),
        vec!["packages/app/same.rs".to_owned()],
    )
    .await?;
    assert!(
        res.is_none(),
        "首候选存在于提交中时截断回退不得误退根目录同名文件"
    );

    // 根目录同名路径仍可独立查询。
    let fallback_ok = load_commit_single_file_diff_inner(
        root,
        separate_data.path(),
        sha,
        truncated_status(),
        vec!["same.rs".to_owned()],
    )
    .await?
    .ok_or_else(|| WorkspaceError::Git("应命中根目录 same.rs".into()))?;
    assert!(fallback_ok.0.contains("+pub fn root() { 2 }"));
    Ok(())
}

#[tokio::test]
async fn dirty_line_counts_upstream_and_detached_head() -> Result<(), Box<dyn std::error::Error>> {
    let dir = init_git_repo("git-stats", Some("main"));
    let root = dir.path();
    // 换到一个还没有提交的分支。
    git(root, &["checkout", "-q", "--orphan", "fresh"]);
    git(root, &["rm", "-rqf", "."]);
    git(root, &["branch", "-D", "main"]);
    // 还没有提交：暂存的新文件照样有行数，分支列表为空。
    std::fs::write(root.join("both.txt"), "1\n2\n")?;
    git(root, &["add", "both.txt"]);
    let unborn = load_git_graph(root, Path::new(""), 10, None, None, None).await?;
    assert_eq!(
        (unborn.dirty_files[0].additions, unborn.detached_sha),
        (2, None)
    );
    assert!(unborn.branches.is_empty() && unborn.commits.is_empty());

    git(root, &["commit", "-m", "初始"]);
    git(root, &["branch", "--track", "tracked", "fresh"]);
    std::fs::write(root.join("both.txt"), "1\n2\n3\n")?;
    git(root, &["add", "both.txt"]);
    std::fs::write(root.join("both.txt"), "1\n")?;
    std::fs::write(root.join("new.txt"), "a\nb\nc\nd\n")?;
    std::fs::write(root.join("bin.dat"), b"\0\x01")?;
    let graph = load_git_graph(root, Path::new(""), 10, None, None, None).await?;
    let counts: Vec<_> = graph
        .dirty_files
        .iter()
        .map(|f| (f.path.as_str(), f.staged, f.additions, f.deletions))
        .collect();
    assert_eq!(
        counts,
        [
            ("both.txt", true, 1, 0),
            ("both.txt", false, 0, 2),
            ("bin.dat", false, 0, 0),
            ("new.txt", false, 4, 0),
        ]
    );
    let upstream = |name: &str| {
        let branch = graph.branches.iter().find(|b| b.name == name);
        branch.and_then(|b| b.upstream.as_deref())
    };
    assert_eq!(
        (upstream("tracked"), upstream("fresh")),
        (Some("fresh"), None)
    );

    git(root, &["checkout", "-q", "--detach"]);
    let detached = load_git_graph(root, Path::new(""), 10, None, None, None).await?;
    let head = run_git(root, &["rev-parse", "--short", "HEAD"]).await?;
    assert_eq!(detached.detached_sha.as_deref(), Some(head.trim()));
    assert!(detached.branches.iter().all(|b| !b.current));
    Ok(())
}

#[tokio::test]
async fn commit_totals_unpushed_marks_and_base_range() -> Result<(), WorkspaceError> {
    let dir = init_git_repo("git-totals", Some("main"));
    let root = dir.path();
    // 远端停在初始提交之后的 main 上，随后两边各走各的。
    git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(root, &["checkout", "-q", "-b", "feat"]);
    for name in ["a", "b", "c"] {
        std::fs::write(root.join(name), name).map_err(|e| WorkspaceError::Io(e.to_string()))?;
        git_commit(root, name);
    }
    git(root, &["checkout", "-q", "main"]);
    std::fs::write(root.join("m"), "m").map_err(|e| WorkspaceError::Io(e.to_string()))?;
    git_commit(root, "m");
    git(root, &["checkout", "-q", "feat"]);

    let data = Path::new("");
    let graph = load_git_graph(root, data, 2, Some("HEAD"), None, None).await?;
    assert_eq!((graph.commits.len(), graph.total_commits), (2, 4));
    assert!(graph.commits.iter().all(|c| c.unpushed));
    let all = load_git_graph(root, data, 20, None, None, None).await?;
    let pushed: Vec<_> = all.commits.iter().filter(|c| !c.unpushed).collect();
    assert_eq!((all.total_commits, pushed.len()), (5, 1));
    // 范围参数只看比基线多出来的提交。
    let ahead = load_git_graph(root, data, 20, None, None, Some("main")).await?;
    let messages: Vec<_> = ahead.commits.iter().map(|c| c.message.as_str()).collect();
    assert_eq!((messages, ahead.total_commits), (vec!["c", "b", "a"], 3));
    assert!(matches!(
        load_git_graph(root, data, 20, None, None, Some("--all")).await,
        Err(WorkspaceError::InvalidPath(_))
    ));

    let compare = crate::workspace::git::LocalGitOps::with_data_dir(data.into())
        .git_compare(root, Some("main"), None, false)
        .await?;
    assert_eq!((compare.commit_count, compare.behind_count), (3, 1));
    Ok(())
}
