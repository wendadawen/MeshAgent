//! 回归集成测试：覆盖 Git 特殊仓态、防护、重命名、控制字符注入、SHA-256 与非 UTF-8 路径容错。

use std::path::{Path, PathBuf};
use std::process::Command;

use mesh_protocol::GitDiffScope;
use mesh_server::workspace::{GitDiffQuery, LocalGitOps, WorkspaceError};

type TestRes = Result<(), Box<dyn std::error::Error>>;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git_cmd(dir: &Path, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()?;
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn init_repo(dir: &Path) -> TestRes {
    git_cmd(dir, &["init", "-b", "main"])?;
    std::fs::write(dir.join("seed.txt"), "hello\n")?;
    git_cmd(dir, &["add", "."])?;
    git_cmd(dir, &["commit", "-m", "seed"])?;
    Ok(())
}

#[tokio::test]
async fn git_graph_and_detail_handle_ctrl_chars_and_large_timestamps() -> TestRes {
    let base = TempDir::new("mesh-git-ctrl-ts")?;
    let repo = base.path();
    git_cmd(repo, &["init", "-b", "main"])?;
    std::fs::write(repo.join("a.txt"), "1\n")?;
    git_cmd(repo, &["add", "."])?;
    let out = Command::new("git")
        .current_dir(repo)
        .args(["commit", "-m", "fake\x1ecommit\x1ffields\nbody\x1eend"])
        .env("GIT_AUTHOR_NAME", "Au\x1e\x1fThor")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_AUTHOR_DATE", "99999999999999999 +0000")
        .env("GIT_COMMITTER_NAME", "Au\x1e\x1fThor")
        .env("GIT_COMMITTER_EMAIL", "a@example.com")
        .env("GIT_COMMITTER_DATE", "99999999999999999 +0000")
        .output()?;
    if !out.status.success() {
        // 部分平台 git 限制日期上限，退回常规日期验证分隔符注入。
        git_cmd(
            repo,
            &["commit", "-m", "fake\x1ecommit\x1ffields\nbody\x1eend"],
        )?;
    }
    let sha = git_cmd(repo, &["rev-parse", "HEAD"])?;
    let ops = LocalGitOps::with_data_dir(PathBuf::new());

    let graph = ops.git_graph(repo, 20, None, None).await?;
    assert_eq!(graph.commits.len(), 1, "控制字符不得伪造额外提交节点");
    assert_eq!(graph.commits[0].sha, sha);
    assert!(graph.commits[0].message.contains("fake"));

    let detail = ops.git_commit_detail(repo, &sha, None).await?;
    assert_eq!(detail.sha, sha);
    assert!(detail.message.contains("body"));
    Ok(())
}

#[tokio::test]
async fn git_mv_secret_blocks_all_worktree_diff_scopes() -> TestRes {
    let base = TempDir::new("mesh-git-mv-sec")?;
    let repo = base.path();
    std::fs::create_dir_all(repo.join("secrets"))?;
    std::fs::write(
        repo.join("secrets/hub.key"),
        "SECRET_LINE_1=very_sensitive\nSECRET_LINE_2=also_sensitive\n",
    )?;
    git_cmd(repo, &["init", "-b", "main"])?;
    git_cmd(repo, &["add", "."])?;
    git_cmd(repo, &["commit", "-m", "seed secret"])?;

    git_cmd(repo, &["mv", "secrets/hub.key", "safe.txt"])?;
    std::fs::write(
        repo.join("safe.txt"),
        "SECRET_LINE_1=very_sensitive\nSECRET_LINE_2=also_sensitive\nEXTRA=1\n",
    )?;

    let ops = LocalGitOps::with_data_dir(repo.to_path_buf());
    for scope in [
        GitDiffScope::Unstaged,
        GitDiffScope::Head,
        GitDiffScope::Auto,
    ] {
        let all = ops
            .git_diff(
                repo,
                GitDiffQuery {
                    path: None,
                    scope,
                    ..Default::default()
                },
            )
            .await?;
        assert!(
            !all.diff.contains("very_sensitive"),
            "全仓 {scope:?} 不得泄露暂存重命名后的密钥原文: {}",
            all.diff
        );
        let single = ops
            .git_diff(
                repo,
                GitDiffQuery {
                    path: Some("safe.txt"),
                    scope,
                    ..Default::default()
                },
            )
            .await;
        assert!(
            matches!(single, Err(WorkspaceError::FileAccessDenied(_))),
            "单文件 {scope:?} 必须拒绝敏感重命名目标: {single:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn git_rejects_blob_sha_peels_annotated_tag_and_resolves_subdir_same_name() -> TestRes {
    let base = TempDir::new("mesh-git-obj")?;
    let repo = base.path();
    std::fs::create_dir_all(repo.join("secrets"))?;
    std::fs::create_dir_all(repo.join("sub"))?;
    std::fs::write(repo.join("secrets/internal.db"), "TOP_SECRET_BLOB\n")?;
    std::fs::write(repo.join("same.txt"), "root-v1\n")?;
    std::fs::write(repo.join("sub/same.txt"), "sub-v1\n")?;
    git_cmd(repo, &["init", "-b", "main"])?;
    git_cmd(repo, &["add", "."])?;
    git_cmd(repo, &["commit", "-m", "init"])?;

    let blob_sha = git_cmd(repo, &["rev-parse", "HEAD:secrets/internal.db"])?;
    let ops = LocalGitOps::with_data_dir(repo.to_path_buf());
    assert!(
        ops.git_commit_detail(repo, &blob_sha, None).await.is_err(),
        "不得把敏感 Blob SHA 当作提交返回内容"
    );
    let search_blob = ops.git_graph(repo, 10, None, Some(&blob_sha)).await?;
    assert!(search_blob.commits.is_empty());

    std::fs::write(repo.join("same.txt"), "root-v2\n")?;
    std::fs::write(repo.join("sub/same.txt"), "sub-v2\n")?;
    git_cmd(repo, &["add", "."])?;
    git_cmd(repo, &["commit", "-m", "update both"])?;
    let commit_sha = git_cmd(repo, &["rev-parse", "HEAD"])?;
    git_cmd(repo, &["tag", "-a", "v1.0", "-m", "release tag"])?;
    let tag_sha = git_cmd(repo, &["rev-parse", "refs/tags/v1.0"])?;
    assert_ne!(tag_sha, commit_sha);

    let tagged_detail = ops.git_commit_detail(repo, &tag_sha, None).await?;
    assert_eq!(tagged_detail.sha, commit_sha);
    assert!(tagged_detail.files.iter().any(|f| f.path == "sub/same.txt"));

    let sub_detail = ops
        .git_commit_detail(&repo.join("sub"), &commit_sha, Some("sub/same.txt"))
        .await?;
    assert!(sub_detail.diff.contains("+sub-v2"));
    assert!(!sub_detail.diff.contains("+root-v2"));
    Ok(())
}

#[tokio::test]
async fn git_tolerates_head_filename_sha256_unborn_binary_tail_and_diff_header_injection() -> TestRes
{
    let base = TempDir::new("mesh-git-ambig")?;
    let repo = base.path();
    init_repo(repo)?;
    let sha = git_cmd(repo, &["rev-parse", "HEAD"])?;
    let short = &sha[..7];
    std::fs::write(repo.join("HEAD"), "not a ref\n")?;
    std::fs::write(repo.join(short), "not a sha\n")?;
    let ops = LocalGitOps::with_data_dir(PathBuf::new());
    let graph = ops.git_graph(repo, 10, None, Some(short)).await?;
    assert_eq!(graph.commits.len(), 1);
    assert_eq!(graph.commits[0].sha, sha);
    let detail = ops.git_commit_detail(repo, short, None).await?;
    assert_eq!(detail.sha, sha);
    let diff = ops
        .git_diff(
            repo,
            GitDiffQuery {
                scope: GitDiffScope::Head,
                ..Default::default()
            },
        )
        .await?;
    assert!(!diff.diff.contains("ambiguous argument"));

    let mut tail_bin = vec![b'a'; 9000];
    tail_bin.push(0);
    tail_bin.extend_from_slice(b"tail");
    std::fs::write(repo.join("tailbin.txt"), tail_bin)?;
    let bin_diff = ops
        .git_diff(
            repo,
            GitDiffQuery {
                path: Some("tailbin.txt"),
                scope: GitDiffScope::Unstaged,
                ..Default::default()
            },
        )
        .await?;
    assert!(bin_diff.diff.is_empty());

    #[cfg(unix)]
    {
        let tricky = "a\n+++ b_evil.txt";
        std::fs::write(repo.join(tricky), "payload\n")?;
        let tricky_diff = ops
            .git_diff(
                repo,
                GitDiffQuery {
                    path: Some(tricky),
                    scope: GitDiffScope::Unstaged,
                    ..Default::default()
                },
            )
            .await?;
        assert!(tricky_diff.diff.contains("+++ \"b/a\\n+++ b_evil.txt\""));
        assert!(!tricky_diff.diff.contains("\n+++ b_evil.txt"));
    }

    let sha256_base = TempDir::new("mesh-git-sha256")?;
    let r256 = sha256_base.path();
    let init_256 = Command::new("git")
        .current_dir(r256)
        .args(["init", "--object-format=sha256", "-b", "main"])
        .output()?;
    if init_256.status.success() {
        std::fs::write(r256.join("new.txt"), "hi\n")?;
        git_cmd(r256, &["add", "new.txt"])?;
        let unborn = ops
            .git_diff(
                r256,
                GitDiffQuery {
                    scope: GitDiffScope::Head,
                    ..Default::default()
                },
            )
            .await?;
        assert!(unborn.diff.contains("+hi"));
        git_cmd(r256, &["commit", "-m", "first256"])?;
        let full64 = git_cmd(r256, &["rev-parse", "HEAD"])?;
        assert_eq!(full64.len(), 64);
        let found = ops.git_graph(r256, 10, None, Some(&full64)).await?;
        assert_eq!(found.commits.len(), 1);
        assert_eq!(found.commits[0].sha, full64);
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn git_survives_unrelated_non_utf8_filename() -> TestRes {
    use std::io::Write as _;
    use std::process::Stdio;

    let base = TempDir::new("mesh-git-nonutf8")?;
    let repo = base.path();
    init_repo(repo)?;
    let blob = git_cmd(repo, &["rev-parse", "HEAD:seed.txt"])?;
    // 通过 git mktree 在索引/提交树中注入非 UTF-8 文件名（兼容 macOS APFS，不依赖文件系统允许非法字节）。
    let mut child = Command::new("git")
        .current_dir(repo)
        .args(["mktree", "-z"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let mut entry = b"100644 blob ".to_vec();
        entry.extend_from_slice(blob.as_bytes());
        entry.push(b'\t');
        entry.extend_from_slice(&[0xff, 0xfe, b'.', b't', b'x', b't', 0]);
        stdin.write_all(&entry)?;
    }
    let mktree = child.wait_with_output()?;
    assert!(mktree.status.success());
    let tree_sha = String::from_utf8_lossy(&mktree.stdout).trim().to_owned();
    let bad_commit = git_cmd(repo, &["commit-tree", &tree_sha, "-p", "HEAD", "-m", "bad"])?;
    git_cmd(repo, &["reset", "--soft", &bad_commit])?;
    git_cmd(repo, &["read-tree", &bad_commit])?;

    std::fs::write(repo.join("good.txt"), "ok\n")?;
    let ops = LocalGitOps::with_data_dir(PathBuf::new());
    let graph = ops.git_graph(repo, 10, None, None).await?;
    assert!(graph.dirty_files.iter().any(|f| f.path == "good.txt"));
    let diff = ops
        .git_diff(
            repo,
            GitDiffQuery {
                path: Some("good.txt"),
                scope: GitDiffScope::Unstaged,
                ..Default::default()
            },
        )
        .await?;
    assert!(diff.diff.contains("+ok"));
    Ok(())
}
