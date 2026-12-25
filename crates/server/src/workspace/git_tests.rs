use super::*;
use crate::workspace::git_diff_filter::RepoPaths;
use crate::workspace::test_support::{TestDir, git, git_commit, git_commit_staged, init_git_repo};

#[tokio::test]
async fn repo_root_detects_git_repo_and_rejects_non_repo() -> Result<(), WorkspaceError> {
    let root = init_git_repo("git", None);
    let nested = root.join("nested");
    tokio::fs::create_dir_all(&nested)
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    let non_git = TestDir::new("nongit");

    let canonical_root = tokio::fs::canonicalize(root.path())
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    assert_eq!(
        resolve_repo_root(root.path()).await?,
        Some(canonical_root.clone())
    );
    assert_eq!(resolve_repo_root(&nested).await?, Some(canonical_root));
    assert_eq!(resolve_repo_root(non_git.path()).await?, None);
    assert_eq!(resolve_repo_root(&non_git.join("missing")).await?, None);
    Ok(())
}

#[tokio::test]
async fn git_graph_and_commit_detail_work_on_real_repo() -> Result<(), WorkspaceError> {
    let dir = init_git_repo("git-graph", None);
    let root = dir.path();
    std::fs::write(root.join("note.txt"), "line1\nline2\n")
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    git(root, &["add", "note.txt"]);
    git_commit_staged(root, "add note");
    std::fs::write(root.join("dirty.txt"), "untracked")
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;

    let ops = LocalGitOps::with_data_dir(PathBuf::new());
    let graph = ops.git_graph(root, 20, None, None).await?;
    assert!(!graph.branches.is_empty());
    assert_eq!(graph.dirty_files.len(), 1);
    assert_eq!(graph.dirty_files[0].path, "dirty.txt");
    let dirty_diff = ops
        .git_diff(
            root,
            GitDiffQuery {
                path: Some("dirty.txt"),
                ..Default::default()
            },
        )
        .await?
        .diff;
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
        ops.git_graph(root, 20, Some("HEAD~1"), Some(prefix))
            .await?
            .commits
            .is_empty()
    );
    assert_eq!(
        ops.git_graph(root, 20, Some("HEAD"), Some(prefix))
            .await?
            .commits
            .len(),
        1
    );
    let detail = ops.git_commit_detail(root, &head.sha, None).await?;
    assert_eq!(detail.sha, head.sha);
    assert!(
        detail
            .files
            .iter()
            .any(|f| f.path == "note.txt" && f.additions == 2)
    );
    assert!(detail.diff.is_empty());
    let single = ops
        .git_commit_detail(root, &head.sha, Some("note.txt"))
        .await?;
    assert!(single.diff.contains("+line1"));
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
fn parse_status_files_z_preserves_unicode_spaces_renames_and_filters_hub_internals() {
    let data = Path::new("/tmp/mesh-data");
    let raw = concat!(
        " M README.md\0",
        " M 子目录 app/README.md\0",
        "RM 子目录 app/新 名字.txt\0",
        "旧 名字.txt\0",
        " M 子目录 app/a -> b.txt\0",
        "R  safe.txt\0",
        "secrets/hub.key\0",
        "?? 子目录 app/未跟踪 笔记.txt\0",
        "?? 子目录 app/.env\0",
        "?? secrets/token.txt\0",
    );
    let parsed = git_graph::parse_status_files_z(raw, &RepoPaths::new(data, data));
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
            ("子目录 app/.env", "?", false),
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
    let files = crate::workspace::git_diff_filter::parse_commit_files(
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
async fn load_git_diff_blocks_hub_symlink_and_reads_user_env_and_special_filenames() {
    let base = TestDir::new("graph-diff");
    let repo = base.join("repo");
    let data = base.join("hub_data");
    std::fs::create_dir_all(repo.join("docs")).expect("创建 docs");
    std::fs::create_dir_all(repo.join("a")).expect("创建 a");
    std::fs::create_dir_all(data.join("secrets")).expect("创建 hub secrets");
    std::fs::write(data.join("secrets/hub.key"), "HUB_KEY=1\n").expect("写 hub.key");

    git(&repo, &["init"]);
    std::fs::write(repo.join(".env"), "APP_ENV=v1\n").expect("写 .env");
    std::fs::write(repo.join("docs/v1..v2.md"), "v1\n").expect("写 v1..v2.md");
    std::fs::write(repo.join("-notes.txt"), "n1\n").expect("写 -notes.txt");
    std::fs::write(repo.join(":draft.md"), "d1\n").expect("写 :draft.md");
    git_commit(&repo, "init");

    // `a/hub_link` 指向 Hub 内部 secrets 必须拦截；用户项目内的 `.env` 改动正常放行。
    std::os::unix::fs::symlink(data.join("secrets/hub.key"), repo.join("a/hub_link"))
        .expect("创建 a/hub_link 软链");
    std::fs::write(repo.join(".env"), "APP_ENV=v2\n").expect("改 .env");
    std::fs::write(repo.join("docs/v1..v2.md"), "v2\n").expect("改 v1..v2.md");
    std::fs::write(repo.join("-notes.txt"), "n2\n").expect("改 -notes.txt");
    std::fs::write(repo.join(":draft.md"), "d2\n").expect("改 :draft.md");

    let env_diff = git_file_diff::load_git_diff(
        &repo,
        &data,
        GitDiffQuery {
            path: Some(".env"),
            ..Default::default()
        },
    )
    .await
    .expect("用户 .env 差异应放行")
    .diff;
    assert!(env_diff.contains("+APP_ENV=v2"));
    assert!(matches!(
        git_file_diff::load_git_diff(
            &repo,
            &data,
            GitDiffQuery {
                path: Some("a/hub_link"),
                ..Default::default()
            },
        )
        .await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));
    let all_diff = git_file_diff::load_git_diff(&repo, &data, GitDiffQuery::default())
        .await
        .expect("读取全仓 diff")
        .diff;
    assert!(all_diff.contains("+APP_ENV=v2"));
    assert!(!all_diff.contains("HUB_KEY=1"));

    let v_diff = git_file_diff::load_git_diff(
        &repo,
        &data,
        GitDiffQuery {
            path: Some("docs/v1..v2.md"),
            ..Default::default()
        },
    )
    .await
    .expect("读取 docs/v1..v2.md")
    .diff;
    assert!(v_diff.contains("+v2"));
    let dash_diff = git_file_diff::load_git_diff(
        &repo,
        &data,
        GitDiffQuery {
            path: Some("-notes.txt"),
            ..Default::default()
        },
    )
    .await
    .expect("读取 -notes.txt")
    .diff;
    assert!(dash_diff.contains("+n2"));
    let colon_diff = git_file_diff::load_git_diff(
        &repo,
        &data,
        GitDiffQuery {
            path: Some(":draft.md"),
            ..Default::default()
        },
    )
    .await
    .expect("读取 :draft.md")
    .diff;
    assert!(colon_diff.contains("+d2"));

    // 当会话目录是仓库子目录且传入相对子目录的路径（如 v1..v2.md）时，精确换算为 docs/v1..v2.md 读取 Diff。
    let sub_diff = git_file_diff::load_git_diff(
        &repo.join("docs"),
        &data,
        GitDiffQuery {
            path: Some("v1..v2.md"),
            ..Default::default()
        },
    )
    .await
    .expect("子目录路径读取 Diff")
    .diff;
    assert!(sub_diff.contains("+v2"));

    // 被 .gitignore 忽略的普通新建非敏感测试文件也能生成新增预览 Diff，而敏感 .env 仍严格拒绝。
    std::fs::write(repo.join(".gitignore"), "local_ignored_test.py\n").expect("写 gitignore");
    std::fs::write(
        repo.join("local_ignored_test.py"),
        "def test_ok():\n    assert True\n",
    )
    .expect("写忽略的新测试文件");
    let ign_diff = git_file_diff::load_git_diff(
        &repo,
        &data,
        GitDiffQuery {
            path: Some("local_ignored_test.py"),
            ..Default::default()
        },
    )
    .await
    .expect("读取被忽略的新建非敏感文件 Diff")
    .diff;
    assert!(ign_diff.contains("+def test_ok():"));
}

#[tokio::test]
async fn commit_detail_by_path_reads_tail_file_past_truncation_and_blocks_hub_internals()
-> Result<(), WorkspaceError> {
    let dir = init_git_repo("git-tail", None);
    let root = dir.path();
    let huge = "0123456789abcdef".repeat(20_000); // ~320 KB > 256 KB
    std::fs::write(root.join("a_huge.html"), format!("{huge}\n"))
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    std::fs::write(root.join("z_中文日志.md"), "第一行\n第二行\n")
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    std::fs::write(root.join(".env"), "APP_MODE=dev\n")
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    std::fs::create_dir_all(root.join("secrets"))
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    std::fs::write(root.join("secrets/hub.key"), "HUB_SECRET=1\n")
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    git_commit(root, "huge html plus small note");

    // 当 data_dir 与仓库路径重合时，仅拦截 Hub 内部 secrets，不拦截用户 .env。
    let ops = LocalGitOps::with_data_dir(root.to_path_buf());
    let graph = ops.git_graph(root, 10, None, None).await?;
    let head = graph
        .commits
        .first()
        .ok_or_else(|| WorkspaceError::Git("missing head".into()))?;

    // 不传 path 时仅返回变更文件清单，不拉取大 HTML 整包 diff；Hub 内部路径自动过滤。
    let whole = ops.git_commit_detail(root, &head.sha, None).await?;
    assert!(!whole.truncated);
    assert!(whole.diff.is_empty());
    assert!(whole.files.iter().any(|f| f.path == "z_中文日志.md"));
    assert!(whole.files.iter().any(|f| f.path == ".env"));
    assert!(whole.files.iter().all(|f| f.path != "secrets/hub.key"));

    // 按单文件拉取时，直接得到该文件的完整未截断 diff；Hub 内部路径依然拦截。
    let tail = ops
        .git_commit_detail(root, &head.sha, Some("z_中文日志.md"))
        .await?;
    assert!(!tail.truncated);
    assert!(tail.diff.contains("+第一行"));
    assert!(tail.diff.contains("+第二行"));

    let big = ops
        .git_commit_detail(root, &head.sha, Some("a_huge.html"))
        .await?;
    assert!(big.truncated);
    assert!(!big.diff.is_empty());

    let env_detail = ops.git_commit_detail(root, &head.sha, Some(".env")).await?;
    assert!(env_detail.diff.contains("+APP_MODE=dev"));
    assert!(matches!(
        ops.git_commit_detail(root, &head.sha, Some("secrets/hub.key"))
            .await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));
    Ok(())
}

#[tokio::test]
async fn driver_disables_use_git_config_single_source_and_fail_closed()
-> Result<(), Box<dyn std::error::Error>> {
    let base = TestDir::new("git-inc");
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
    assert!(ISOLATED_GIT_PREFIX.contains(&"safe.directory=*"));
    let mut cmd = Command::new("git");
    configure_isolated_git_env(&mut cmd);
    if let Some(expected_path) = mesh_execution::tool_search_path() {
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(
            envs.iter()
                .any(|(k, v)| *k == "PATH" && *v == Some(expected_path.as_os_str()))
        );
    }
}
