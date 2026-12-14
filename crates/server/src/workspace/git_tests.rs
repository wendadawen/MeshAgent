use super::*;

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
    let (dirty_diff, _) = ops.git_diff(&root, Some("dirty.txt"), false).await?;
    assert!(dirty_diff.contains("+untracked"));
    assert!(graph.commits.len() >= 2);
    let head = graph
        .commits
        .first()
        .ok_or_else(|| WorkspaceError::Git("missing head".into()))?;
    assert_eq!(head.message, "add note");

    let detail = ops.git_commit_detail(&root, &head.sha).await?;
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
    let parsed = git_graph::parse_status_files_z(raw, repo, data);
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
    let (out, err, capped) = read_pipes(tokio::io::empty(), tokio::io::repeat(0))
        .await
        .unwrap();
    assert!(capped && out.is_empty());
    assert_eq!(err.len(), STDERR_LIMIT);
}

#[test]
fn commit_rename_and_copy_preserve_exact_destination_names() {
    let files = git_graph::parse_commit_files(
        Path::new("."),
        Path::new(""),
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
