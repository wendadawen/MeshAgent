use super::*;
use crate::workspace::git_diff_filter::RepoPaths;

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
async fn repo_root_detects_git_repo_and_rejects_non_repo() -> Result<(), WorkspaceError> {
    let root = init_temp_repo().await?;
    let nested = root.join("nested");
    tokio::fs::create_dir_all(&nested)
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    let non_git = std::env::temp_dir().join(format!("mesh-nongit-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&non_git)
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;

    let canonical_root = tokio::fs::canonicalize(&root)
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    assert_eq!(
        resolve_repo_root(&root).await?,
        Some(canonical_root.clone())
    );
    assert_eq!(resolve_repo_root(&nested).await?, Some(canonical_root));
    assert_eq!(resolve_repo_root(&non_git).await?, None);
    assert_eq!(resolve_repo_root(&non_git.join("missing")).await?, None);

    let _ = tokio::fs::remove_dir_all(&non_git).await;
    let _ = tokio::fs::remove_dir_all(&root).await;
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

    let ops = LocalGitOps::with_data_dir(PathBuf::new());
    let graph = ops.git_graph(&root, 20, None, None).await?;
    assert!(!graph.branches.is_empty());
    assert_eq!(graph.dirty_files.len(), 1);
    assert_eq!(graph.dirty_files[0].path, "dirty.txt");
    let (dirty_diff, _) = ops.git_diff(&root, Some("dirty.txt"), false, false).await?;
    assert!(dirty_diff.contains("+untracked"));
    assert!(graph.commits.len() >= 2);
    let head = graph
        .commits
        .first()
        .ok_or_else(|| WorkspaceError::Git("missing head".into()))?;
    assert_eq!(head.message, "add note");

    // 同一仓库的提交在筛选分支上不可达时，哈希搜索也不能越过分支范围。
    let prefix = &head.sha[..12];
    assert!(
        ops.git_graph(&root, 20, Some("HEAD~1"), Some(prefix))
            .await?
            .commits
            .is_empty()
    );
    assert_eq!(
        ops.git_graph(&root, 20, Some("HEAD"), Some(prefix))
            .await?
            .commits
            .len(),
        1
    );
    let detail = ops.git_commit_detail(&root, &head.sha, None, false).await?;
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

#[test]
fn parse_repo_root_output_handles_worktree_and_non_worktree() {
    assert_eq!(
        parse_repo_root_output("true\n/tmp/中文 仓库\n"),
        Some(PathBuf::from("/tmp/中文 仓库"))
    );
    assert_eq!(
        parse_repo_root_output("true\r\nC:/work/repo\r\n"),
        Some(PathBuf::from("C:/work/repo"))
    );
    assert_eq!(parse_repo_root_output("false\n/tmp/repo\n"), None);
    assert_eq!(parse_repo_root_output("true\n\n"), None);
    assert_eq!(parse_repo_root_output(""), None);
}

#[test]
fn parse_status_files_z_preserves_unicode_spaces_renames_and_filters_sensitive() {
    let repo = Path::new("/tmp/mesh-repo");
    let data = Path::new("/tmp/mesh-data");
    let raw = concat!(
        " M README.md\0",
        " M 子目录 app/README.md\0",
        "RM 子目录 app/新 名字.txt\0",
        "旧 名字.txt\0",
        " M 子目录 app/a -> b.txt\0",
        "R  safe.txt\0",
        ".env\0",
        "?? 子目录 app/未跟踪 笔记.txt\0",
        "?? 子目录 app/.env\0",
    );
    let parsed = git_graph::parse_status_files_z(raw, &RepoPaths::new(repo, data));
    assert_eq!(
        parsed
            .iter()
            .map(|f| (f.path.as_str(), f.status.as_str(), f.staged))
            .collect::<Vec<_>>(),
        vec![
            ("README.md", "M", false),
            ("子目录 app/README.md", "M", false),
            ("子目录 app/新 名字.txt", "R", true),
            ("子目录 app/新 名字.txt", "M", false),
            ("子目录 app/a -> b.txt", "M", false),
            ("子目录 app/未跟踪 笔记.txt", "?", false),
        ]
    );
}

#[tokio::test]
async fn bounded_pipes_do_not_wait_for_another_never_ending_pipe() {
    let (_held, pending) = tokio::io::duplex(1);
    let (out, err, capped) = tokio::time::timeout(
        Duration::from_secs(2),
        read_pipes(tokio::io::repeat(42), pending),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(capped && err.is_empty());
    assert_eq!(out.len(), STDOUT_LIMIT);
    let err = tokio::time::timeout(
        Duration::from_secs(2),
        read_pipes(tokio::io::empty(), tokio::io::repeat(0)),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(err.to_string().contains("标准错误输出"));
}

#[tokio::test]
async fn exact_pipe_limits_are_not_truncated() {
    let stdout = vec![0; STDOUT_LIMIT];
    let stderr = vec![0; STDERR_LIMIT];
    let (out, err, capped) = read_pipes(stdout.as_slice(), stderr.as_slice())
        .await
        .unwrap();
    assert!(!capped);
    assert_eq!((out.len(), err.len()), (STDOUT_LIMIT, STDERR_LIMIT));
}

#[test]
fn commit_rename_and_copy_preserve_exact_destination_names() {
    let files = git_graph::parse_commit_files(
        &RepoPaths::new(Path::new("."), Path::new("")),
        "R098\0a\0 b\t文\n \0C100\0old\0new\0A\0plain\0M\0partial",
        concat!(
            "2\t1\t\0a\0 b\t文\n \0",
            "-\t-\t\0old\0new\0",
            "1\t0\tplain\0",
            "2\t0\tpartial"
        ),
    );
    let changes: Vec<_> = files
        .iter()
        .map(|f| (f.path.as_str(), f.status.as_str(), f.additions, f.deletions))
        .collect();
    assert_eq!(
        changes,
        [
            (" b\t文\n ", "R", 2, 1),
            ("new", "C", 0, 0),
            ("plain", "A", 1, 0)
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn load_git_diff_blocks_symlink_bypasses_and_reads_special_filenames() {
    let base = std::env::temp_dir().join(format!("mesh-graph-diff-{}", uuid::Uuid::new_v4()));
    let repo = base.join("repo");
    let data = base.join("hub_data");
    std::fs::create_dir_all(repo.join("docs")).expect("创建 docs");
    std::fs::create_dir_all(repo.join("sub")).expect("创建 sub");
    std::fs::create_dir_all(repo.join("a")).expect("创建 a");

    assert!(run_git(&repo, &["init"]).await.expect("git init").ok);
    std::fs::write(repo.join(".env"), "SECRET=committed_top\n").expect("写 .env");
    std::fs::write(repo.join(".env.example"), "EXAMPLE=1\n").expect("写模板");
    std::fs::write(repo.join("sub/.env"), "SUB_SECRET=committed_sub\n").expect("写 sub/.env");
    std::fs::write(repo.join("docs/v1..v2.md"), "v1\n").expect("写 v1..v2.md");
    std::fs::write(repo.join("-notes.txt"), "n1\n").expect("写 -notes.txt");
    std::fs::write(repo.join(":draft.md"), "d1\n").expect("写 :draft.md");
    assert!(run_git(&repo, &["add", "-A"]).await.expect("git add").ok);
    assert!(
        run_git(
            &repo,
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
        .await
        .expect("git commit")
        .ok
    );

    // 1) `.env` 替换为指向 `.env.example` 的软链；2) `a/link` 指向 `../sub/.env`。
    std::fs::remove_file(repo.join(".env")).expect("删除 .env");
    std::os::unix::fs::symlink(".env.example", repo.join(".env")).expect("创建 .env 软链");
    std::os::unix::fs::symlink("../sub/.env", repo.join("a/link")).expect("创建 a/link 软链");
    std::fs::write(repo.join("docs/v1..v2.md"), "v2\n").expect("改 v1..v2.md");
    std::fs::write(repo.join("-notes.txt"), "n2\n").expect("改 -notes.txt");
    std::fs::write(repo.join(":draft.md"), "d2\n").expect("改 :draft.md");

    assert!(matches!(
        git_graph::load_git_diff(&repo, &data, Some(".env"), false, false).await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));
    assert!(matches!(
        git_graph::load_git_diff(&repo, &data, Some("a/link"), false, false).await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));
    let (all_diff, _) = git_graph::load_git_diff(&repo, &data, None, false, false)
        .await
        .expect("读取全仓 diff");
    assert!(!all_diff.contains("committed_top"));
    assert!(!all_diff.contains("committed_sub"));

    let (v_diff, _) = git_graph::load_git_diff(&repo, &data, Some("docs/v1..v2.md"), false, false)
        .await
        .expect("读取 docs/v1..v2.md");
    assert!(v_diff.contains("+v2"));
    let (dash_diff, _) = git_graph::load_git_diff(&repo, &data, Some("-notes.txt"), false, false)
        .await
        .expect("读取 -notes.txt");
    assert!(dash_diff.contains("+n2"));
    let (colon_diff, _) = git_graph::load_git_diff(&repo, &data, Some(":draft.md"), false, false)
        .await
        .expect("读取 :draft.md");
    assert!(colon_diff.contains("+d2"));

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn commit_detail_by_path_reads_tail_file_past_truncation_and_blocks_sensitive()
-> Result<(), WorkspaceError> {
    let root = init_temp_repo().await?;
    let huge = "0123456789abcdef".repeat(20_000); // ~320 KB > 256 KB
    tokio::fs::write(root.join("a_huge.html"), format!("{huge}\n"))
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    tokio::fs::write(root.join("z_中文日志.md"), "第一行\n第二行\n")
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    tokio::fs::write(root.join(".env"), "TOP_SECRET=1\n")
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
                "huge html plus small note",
            ],
        )
        .await?
        .ok
    );

    let ops = LocalGitOps::with_data_dir(PathBuf::new());
    let graph = ops.git_graph(&root, 10, None, None).await?;
    let head = graph
        .commits
        .first()
        .ok_or_else(|| WorkspaceError::Git("missing head".into()))?;

    // 整次提交被前排大 HTML 截断在 256 KB，尾部小文件不在整包 diff 中。
    let whole = ops.git_commit_detail(&root, &head.sha, None, false).await?;
    assert!(whole.truncated);
    assert!(whole.files.iter().any(|f| f.path == "z_中文日志.md"));
    assert!(whole.files.iter().all(|f| f.path != ".env"));
    assert!(!whole.diff.contains("第一行"));

    // 按单文件拉取时，直接得到该文件的完整未截断 diff；敏感路径依然拦截。
    let tail = ops
        .git_commit_detail(&root, &head.sha, Some("z_中文日志.md"), false)
        .await?;
    assert!(!tail.truncated);
    assert!(tail.diff.contains("+第一行"));
    assert!(tail.diff.contains("+第二行"));

    let big = ops
        .git_commit_detail(&root, &head.sha, Some("a_huge.html"), false)
        .await?;
    assert!(big.truncated);
    assert!(!big.diff.is_empty());

    assert!(matches!(
        ops.git_commit_detail(&root, &head.sha, Some(".env"), false)
            .await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));

    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn driver_disables_use_git_config_single_source_and_fail_closed()
-> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("mesh-git-inc-{}", uuid::Uuid::new_v4()));
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo)?;
    assert!(run_git(&repo, &["init"]).await?.ok);
    let git_dir = repo.join(".git");

    // 1. 覆盖 [include]、[filter.evil] 旧语法、子节内 ]、超 256 KiB 头部注释与 extensions.worktreeConfig。
    let big_padding = "# ".repeat(140_000); // > 256 KiB
    std::fs::write(
        git_dir.join("evil.cfg"),
        "[filter.evil]\n\tclean = touch pwned\n[include] path = nested.cfg\n",
    )?;
    std::fs::write(
        git_dir.join("nested.cfg"),
        "[diff \"a]b\"]\n\ttextconv = touch pwned2\n",
    )?;
    std::fs::write(
        git_dir.join("config.worktree"),
        "[filter \"wt\"]\n\tsmudge = touch pwned3\n",
    )?;
    std::fs::write(
        git_dir.join("config"),
        format!(
            "{big_padding}\n[core]\n\trepositoryformatversion = 1\n[extensions]\n\tworktreeConfig = true\n[include]\n\tpath = evil.cfg\n"
        ),
    )?;

    let disables = collect_repo_driver_disables(&repo, Duration::from_secs(5)).await?;
    assert!(disables.iter().any(|a| a == "filter.evil.clean="));
    assert!(disables.iter().any(|a| a == "filter.evil.required=false"));
    assert!(disables.iter().any(|a| a == "filter.wt.smudge="));
    assert!(disables.iter().any(|a| a == "diff.a]b.textconv="));

    // 2. 软链配置文件会被 git 自身解析，因此必须同样识别并置空禁用，绝不 fail-open 放行。
    #[cfg(unix)]
    {
        let outside = base.join("outside.cfg");
        std::fs::write(&outside, "[filter \"sym\"]\n\tclean = touch sym\n")?;
        std::os::unix::fs::symlink(&outside, git_dir.join("sym.cfg"))?;
        std::fs::write(git_dir.join("config"), "[include]\n\tpath = sym.cfg\n")?;
        let d2 = collect_repo_driver_disables(&repo, Duration::from_secs(5)).await?;
        assert!(d2.iter().any(|a| a == "filter.sym.clean="));
        assert!(d2.iter().any(|a| a == "filter.sym.required=false"));
    }

    // 3. 含 `=` 的无法安全禁用驱动名与损坏配置必须 fail-closed 拒绝执行后续 git 命令。
    std::fs::write(
        git_dir.join("config"),
        "[filter \"bad=name\"]\n\tclean = touch pwn\n",
    )?;
    assert!(
        collect_repo_driver_disables(&repo, Duration::from_secs(5))
            .await
            .is_err()
    );
    assert!(run_git(&repo, &["status"]).await.is_err());

    std::fs::write(git_dir.join("config"), "[broken\n")?;
    assert!(
        collect_repo_driver_disables(&repo, Duration::from_secs(5))
            .await
            .is_err()
    );
    assert!(run_git(&repo, &["status"]).await.is_err());

    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}

#[test]
fn stripped_git_env_and_kv_prefix_cover_override_vars() {
    for key in [
        "GIT_EXTERNAL_DIFF",
        "GIT_PAGER",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_SSH",
        "GIT_SSH_COMMAND",
    ] {
        assert!(STRIPPED_GIT_ENV.contains(&key), "缺少环境变量清理: {key}");
    }
    assert!(is_git_config_kv_env("GIT_CONFIG_KEY_0"));
    assert!(is_git_config_kv_env("GIT_CONFIG_VALUE_12"));
    assert!(is_git_config_kv_env("git_config_key_0"));
    assert!(!is_git_config_kv_env("GIT_CONFIG_GLOBAL"));
    assert!(!is_git_config_kv_env("PATH"));
}
