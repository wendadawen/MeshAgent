//! 安全回归集成测试：覆盖 BUG-200（TOCTOU 软链窃密）、BUG-720（硬链接窃密绕过）、BUG-772（server.log 硬链接污染）与 BUG-964（Git 隔离环境）。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, Ordering};

use mesh_server::logging::read_server_log_tail;
use mesh_server::workspace::external_files::PathPolicy;
use mesh_server::workspace::{GitDiffQuery, LocalFileSystem, LocalGitOps, WorkspaceError};
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("mesh-{prefix}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.path.join(rel)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn run_git_ok(dir: &Path, args: &[&str]) -> std::io::Result<()> {
    let status = Command::new("git").arg("-C").arg(dir).args(args).status()?;
    if !status.success() {
        return Err(std::io::Error::other(format!("git {args:?} 执行失败")));
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn bug200_confined_open_blocks_leaf_and_intermediate_symlinks_and_hardlinks() {
    use std::os::unix::fs::symlink;

    let base = TempDir::new("sec-bug200-open").unwrap();
    let data = base.join("hub-data");
    let root = base.join("repo");
    std::fs::create_dir_all(data.join("secrets")).unwrap();
    std::fs::create_dir_all(root.join("sub")).unwrap();
    let hub_key = data.join("secrets/hub.key");
    std::fs::write(&hub_key, "HUB_KEY_TOCTOU_SECRET\n").unwrap();
    std::fs::write(root.join("sub/normal.txt"), "hello\n").unwrap();

    symlink(&hub_key, root.join("sub/leaf_sym.txt")).unwrap();
    symlink(data.join("secrets"), root.join("dir_sym")).unwrap();
    std::fs::hard_link(&hub_key, root.join("sub/hardlink_key.txt")).unwrap();
    std::fs::hard_link(root.join("sub/normal.txt"), root.join("sub/normal_hl.txt")).unwrap();

    let canon_root = std::fs::canonicalize(&root).unwrap();
    let policy = PathPolicy::new(&data);

    assert!(
        policy
            .open_confined_regular_file(&canon_root, "sub/normal.txt")
            .is_ok()
    );
    // 非敏感普通工作区文件硬链接不应被误判为 Hub 密钥。
    assert!(!policy.is_sensitive_file(&canon_root.join("sub/normal_hl.txt")));
    assert!(
        policy
            .open_confined_regular_file(&canon_root, "sub/normal_hl.txt")
            .is_ok()
    );

    for blocked in [
        "sub/leaf_sym.txt",
        "dir_sym/hub.key",
        "sub/hardlink_key.txt",
        "../hub-data/secrets/hub.key",
        "/etc/passwd",
        "",
    ] {
        assert!(
            policy
                .open_confined_regular_file(&canon_root, blocked)
                .is_err(),
            "受限安全打开必须拒绝: {blocked}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn bug200_search_files_never_leaks_hub_key_under_concurrent_symlink_swap() {
    use std::os::unix::fs::symlink;

    let base = TempDir::new("sec-bug200-search").unwrap();
    let data = base.join("hub-data");
    let root = base.join("workspace");
    std::fs::create_dir_all(data.join("secrets")).unwrap();
    std::fs::create_dir_all(root.join("nested")).unwrap();

    let secret_marker = "BUG200_UNIQUE_HUB_KEY_SECRET_9911";
    let hub_key = data.join("secrets/hub.key");
    std::fs::write(&hub_key, format!("{secret_marker}\n")).unwrap();

    // 铺设若干普通文件以拉长扫描循环，在并发替换窗口中反复将目标文件与中间目录切换为指向 hub.key 的软链。
    for i in 0..24 {
        std::fs::write(root.join(format!("pad_{i:02}.txt")), "harmless content\n").unwrap();
    }
    let victim_slot = root.join("nested/target.txt");
    std::fs::write(&victim_slot, "harmless target\n").unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(2));
    let stop_swap = Arc::clone(&stop);
    let barrier_swap = Arc::clone(&barrier);
    let slot_path = victim_slot.clone();
    let key_path = hub_key.clone();

    let swapper = std::thread::spawn(move || {
        barrier_swap.wait();
        let mut toggle = false;
        while !stop_swap.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(&slot_path);
            if toggle {
                let _ = symlink(&key_path, &slot_path);
            } else {
                let _ = std::fs::write(&slot_path, "harmless target\n");
            }
            toggle = !toggle;
            std::thread::yield_now();
        }
    });

    barrier.wait();
    let fs = LocalFileSystem::with_data_dir(data);
    for _ in 0..40 {
        let hits = fs.search_files(&root, secret_marker).await.unwrap();
        assert!(
            hits.is_empty(),
            "TOCTOU 并发软链替换绝不得泄露 hub.key 内容: {hits:?}"
        );
    }
    stop.store(true, Ordering::Relaxed);
    let _ = swapper.join();
}

#[cfg(unix)]
#[tokio::test]
async fn bug200_git_untracked_diff_never_leaks_hub_key_under_concurrent_symlink_swap() {
    use std::os::unix::fs::symlink;

    let base = TempDir::new("sec-bug200-git").unwrap();
    let data = base.join("hub-data");
    let repo = base.join("repo");
    std::fs::create_dir_all(data.join("secrets")).unwrap();
    std::fs::create_dir_all(&repo).unwrap();

    run_git_ok(&repo, &["init"]).unwrap();
    std::fs::write(repo.join("init.txt"), "init\n").unwrap();
    run_git_ok(&repo, &["add", "init.txt"]).unwrap();
    run_git_ok(
        &repo,
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "init",
        ],
    )
    .unwrap();

    let secret_marker = "BUG200_GIT_DIFF_HUB_KEY_LEAK_7744";
    let hub_key = data.join("secrets/hub.key");
    std::fs::write(&hub_key, format!("{secret_marker}\n")).unwrap();
    let target = repo.join("untracked.txt");
    std::fs::write(&target, "normal untracked\n").unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(2));
    let stop_swap = Arc::clone(&stop);
    let barrier_swap = Arc::clone(&barrier);
    let target_swap = target.clone();
    let key_swap = hub_key.clone();

    let swapper = std::thread::spawn(move || {
        barrier_swap.wait();
        let mut toggle = false;
        while !stop_swap.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(&target_swap);
            if toggle {
                let _ = symlink(&key_swap, &target_swap);
            } else {
                let _ = std::fs::write(&target_swap, "normal untracked\n");
            }
            toggle = !toggle;
            std::thread::yield_now();
        }
    });

    barrier.wait();
    let git_ops = LocalGitOps::with_data_dir(data);
    for _ in 0..25 {
        if let Ok(res) = git_ops
            .git_diff(
                &repo,
                GitDiffQuery {
                    path: Some("untracked.txt"),
                    ..GitDiffQuery::default()
                },
            )
            .await
        {
            assert!(
                !res.diff.contains(secret_marker),
                "Git 未跟踪 diff 并发软链替换绝不得泄露 hub.key: {}",
                res.diff
            );
        }
    }
    stop.store(true, Ordering::Relaxed);
    let _ = swapper.join();
}

#[cfg(unix)]
#[tokio::test]
async fn bug720_hardlink_to_noise_key_db_and_log_is_blocked_across_read_chunk_search_and_git() {
    let base = TempDir::new("sec-bug720").unwrap();
    let data = base.join("hub-data");
    let repo = base.join("project");
    std::fs::create_dir_all(data.join("secrets")).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    run_git_ok(&repo, &["init"]).unwrap();

    let noise_secret = "NOISE_PRIVATE_KEY_44_BYTES_SUPER_SECRET_1234";
    let noise_key = data.join("secrets/noise.key");
    let db_file = data.join("mesh.db");
    let log_file = data.join("server.log");
    std::fs::write(&noise_key, noise_secret).unwrap();
    std::fs::write(&db_file, "SQLITE_PRIVATE_PAYLOAD_720\n").unwrap();
    std::fs::write(&log_file, "SERVER_LOG_PRIVATE_LINE_720\n").unwrap();

    let hl_noise = repo.join("innocent.txt");
    let hl_db = repo.join("innocent_db.txt");
    let hl_log = repo.join("innocent_log.txt");
    std::fs::hard_link(&noise_key, &hl_noise).unwrap();
    std::fs::hard_link(&db_file, &hl_db).unwrap();
    std::fs::hard_link(&log_file, &hl_log).unwrap();

    let normal = repo.join("safe.txt");
    std::fs::write(&normal, "normal readable text\n").unwrap();

    let policy = PathPolicy::new(&data);
    for hl in [&hl_noise, &hl_db, &hl_log] {
        assert!(
            policy.is_sensitive_file(hl),
            "PathPolicy 必须识别硬链接敏感文件"
        );
    }
    assert!(!policy.is_sensitive_file(&normal));

    let fs = LocalFileSystem::with_data_dir(data.clone());
    // 1. 直接文件预览与分片下载必须拦截硬链接。
    let canon_hl = std::fs::canonicalize(&hl_noise).unwrap();
    assert!(matches!(
        fs.read_external_file(&canon_hl).await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));
    assert!(matches!(
        fs.read_file_chunk(&canon_hl, 0, None).await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));

    // 普通单链接文件可正常预览与分片读取。
    let canon_normal = std::fs::canonicalize(&normal).unwrap();
    let content = fs.read_external_file(&canon_normal).await.unwrap();
    assert_eq!(content.content, "normal readable text\n");
    let chunk = fs.read_file_chunk(&canon_normal, 0, None).await.unwrap();
    assert_eq!(chunk.size, "normal readable text\n".len() as u64);

    // 2. 工作区搜索绝不得返回硬链接指向的密钥/数据库/日志内容。
    for needle in [
        "NOISE_PRIVATE_KEY_44_BYTES",
        "SQLITE_PRIVATE_PAYLOAD_720",
        "SERVER_LOG_PRIVATE_LINE_720",
    ] {
        let hits = fs.search_files(&repo, needle).await.unwrap();
        assert!(
            hits.is_empty(),
            "工作区搜索不得泄露硬链接敏感文件: {hits:?}"
        );
    }

    // 3. Git 未跟踪文件预览与全仓 diff 绝不得泄露硬链接敏感文件内容。
    let git_ops = LocalGitOps::with_data_dir(data);
    let diff_res = git_ops
        .git_diff(
            &repo,
            GitDiffQuery {
                path: Some("innocent.txt"),
                ..GitDiffQuery::default()
            },
        )
        .await;
    assert!(
        diff_res.is_err() || !diff_res.unwrap().diff.contains(noise_secret),
        "Git diff 绝不得泄露硬链接指向的 Noise 私钥"
    );
}

#[cfg(unix)]
#[test]
fn bug772_read_server_log_tail_rejects_hardlink_without_reading_or_chmod() {
    use std::os::unix::fs::PermissionsExt as _;

    let base = TempDir::new("sec-bug772").unwrap();
    let data = base.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let victim = base.join("victim.txt");
    std::fs::write(&victim, b"TOP_SECRET_VICTIM_FILE\n").unwrap();
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();

    let log_path = data.join("server.log");
    std::fs::hard_link(&victim, &log_path).unwrap();
    let res = read_server_log_tail(&data, 50);
    assert!(res.is_err(), "硬链接 server.log 必须被拒绝读取");
    assert!(
        mesh_server::fs_util::tighten_private_file(&log_path).is_err(),
        "硬链接文件必须被拒绝收紧权限"
    );
    assert_eq!(std::fs::read(&victim).unwrap(), b"TOP_SECRET_VICTIM_FILE\n");
    let mode = std::fs::symlink_metadata(&victim)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o644);
}

#[cfg(unix)]
#[tokio::test]
async fn bug200_search_files_never_leaks_under_concurrent_intermediate_dir_swap() {
    use std::os::unix::fs::symlink;

    let base = TempDir::new("sec-bug200-dirswap").unwrap();
    let data = base.join("hub-data");
    let root = base.join("workspace");
    let real_sub = base.join("real_sub");
    std::fs::create_dir_all(data.join("secrets")).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&real_sub).unwrap();

    let secret_marker = "BUG200_INTERMEDIATE_DIR_SWAP_SECRET_5588";
    std::fs::write(data.join("secrets/hub.key"), format!("{secret_marker}\n")).unwrap();
    std::fs::write(real_sub.join("hub.key"), "decoy harmless file\n").unwrap();

    let sub_slot = root.join("sub");
    std::fs::create_dir_all(&sub_slot).unwrap();
    std::fs::write(sub_slot.join("hub.key"), "decoy harmless file\n").unwrap();
    for i in 0..16 {
        std::fs::write(root.join(format!("p_{i:02}.txt")), "padding\n").unwrap();
    }

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(2));
    let stop_swap = Arc::clone(&stop);
    let barrier_swap = Arc::clone(&barrier);
    let slot_path = sub_slot.clone();
    let secrets_dir = data.join("secrets");

    let swapper = std::thread::spawn(move || {
        barrier_swap.wait();
        let mut toggle = false;
        while !stop_swap.load(Ordering::Relaxed) {
            let _ = std::fs::remove_dir_all(&slot_path);
            let _ = std::fs::remove_file(&slot_path);
            if toggle {
                let _ = symlink(&secrets_dir, &slot_path);
            } else if std::fs::create_dir_all(&slot_path).is_ok() {
                let _ = std::fs::write(slot_path.join("hub.key"), "decoy harmless file\n");
            }
            toggle = !toggle;
            std::thread::yield_now();
        }
    });

    barrier.wait();
    let fs = LocalFileSystem::with_data_dir(data);
    for _ in 0..35 {
        let hits = fs.search_files(&root, secret_marker).await.unwrap();
        assert!(
            hits.is_empty(),
            "中间目录并发软链替换绝不得泄露 hub.key 内容: {hits:?}"
        );
    }
    stop.store(true, Ordering::Relaxed);
    let _ = swapper.join();
}
