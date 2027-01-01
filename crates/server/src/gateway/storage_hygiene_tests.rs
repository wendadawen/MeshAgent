//! `storage_hygiene` 存储统计、清理保护、软链防护与取消早退单测。

use super::*;

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let d = std::env::temp_dir().join(format!("mh-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn put(p: &Path, len: usize) {
    if let Some(par) = p.parent() {
        fs::create_dir_all(par).unwrap();
    }
    fs::write(p, vec![b'x'; len]).unwrap();
}
fn hash16(s: &str) -> String {
    crate::util::sha256_hex(s.as_bytes())[..16].to_owned()
}
fn never() -> bool {
    false
}

#[test]
fn inspect_and_cleanup_cover_electron_partitions_and_preserve_active_state() {
    let (d, u) = (TempDir::new("inspect"), TempDir::new("ud"));
    let (r, ud) = (&d.0, &u.0);
    for (rel, n) in "mesh.db:100|mesh.db-wal:40|mesh.db-shm:10|server.log:20|server.log.1:30|secrets/key.bin:15|runtime/bg-tokens/live.token:12|bg-tokens/old.token:18|browser-output/s-old/snap.png:50|browser-profile/Cache/a:11|browser-profile/Code Cache/b:12|browser-profile/GPUCache/c:13|browser-profile/Service Worker/CacheStorage/d:14|browser-profile/Partitions/p1/Cache/e:15|browser-profile/Cookies:9|browser-profile/Service Worker/ScriptCache/sc:9|browser-profile/Partitions/p1/Cookies:9".split('|').filter_map(|s| s.split_once(':')) {
        put(&r.join(rel), n.parse().unwrap());
    }
    let act = r
        .join("browser-output")
        .join(hash16("sess-active"))
        .join("live.png");
    put(&act, 30);
    put(&ud.join("Partitions/meshagent-browser/Cache/ec1"), 100);
    put(
        &ud.join("Partitions/persist:meshagent-browser/GPUCache/ec2"),
        200,
    );
    put(&ud.join("Partitions/meshagent-browser/Cookies"), 77);
    let parts = resolve_electron_partitions(r, Some(ud), None);
    assert_eq!(parts.len(), 2);
    let b = inspect_with_partitions(r, &parts, &never);
    assert_eq!(b.db_bytes, 150);
    assert_eq!((b.logs_bytes, b.browser_output_bytes), (50, 80));
    assert_eq!(
        (b.browser_cache_bytes, b.other_bytes, b.total_bytes),
        (365, 72, 717)
    );
    let keep = HashSet::from(["sess-active".to_owned()]);
    cleanup_with_options(r, &parts, Some(&keep), SystemTime::now(), &never);
    let a = inspect_with_partitions(r, &parts, &never);
    assert_eq!((a.browser_cache_bytes, a.browser_output_bytes), (0, 30));
    assert!(act.exists() && !r.join("browser-output/s-old").exists());
    assert!(!r.join("bg-tokens").exists() && r.join("secrets/key.bin").exists());
    assert!(r.join("runtime/bg-tokens/live.token").exists());
    let ck = r.join("browser-profile/Cookies").exists();
    assert!(ck && ud.join("Partitions/meshagent-browser/Cookies").exists());
    let unk = r.join("browser-output/unknown/fresh.png");
    put(&unk, 25);
    cleanup_with_options(
        r,
        &parts,
        None,
        SystemTime::now() + Duration::from_secs(8 * 24 * 3600),
        &never,
    );
    assert!(unk.exists());
}

#[tokio::test]
async fn cleanup_files_reads_active_sessions_from_sqlite_and_protects_output() {
    let dir = TempDir::new("sqlite-active");
    let store = crate::storage::SqliteStore::open(&dir.0).await.unwrap();
    for (id, arch) in [("live", false), ("arch", true)] {
        let s: mesh_protocol::Session = serde_json::from_str(&format!(
            r#"{{"id":"{id}","title":"{id}","provider":"mock","model":"m","permission":"auto","status":"idle","external_id":null,"parent_id":null,"archived":{arch},"context_used":null,"created_at":1,"updated_at":1}}"#
        )).unwrap();
        store.save_session(&s).await.unwrap();
    }
    let live = dir.0.join("browser-output").join(hash16("live"));
    let arch = dir.0.join("browser-output").join(hash16("arch"));
    put(&live.join("a.png"), 42);
    put(&arch.join("b.png"), 42);
    let future = SystemTime::now() + Duration::from_secs(8 * 24 * 3600);
    startup_sweep_at(&dir.0, future, &never);
    assert!(live.join("a.png").is_file());
    assert!(!arch.exists());
    put(&arch.join("b.png"), 42);
    let root = dir.0.clone();
    tokio::task::spawn_blocking(move || cleanup_files_cancellable(&root, &never))
        .await
        .unwrap();
    assert!(live.join("a.png").exists() && !arch.exists());
}

#[test]
fn startup_sweep_only_removes_expired_output_and_legacy_bg_tokens() {
    let dir = TempDir::new("sweep");
    let r = &dir.0;
    let fresh = r.join("browser-output/s1/fresh.png");
    let old = r.join("browser-output/s2/old.png");
    for p in [
        &fresh,
        &old,
        &r.join("bg-tokens/stale.token"),
        &r.join("runtime/bg-tokens/active.token"),
    ] {
        put(p, 10);
    }
    fs::create_dir_all(r.join("browser-output/empty")).unwrap();
    let now = SystemTime::now() + Duration::from_secs(8 * 24 * 3600);
    let f = fs::OpenOptions::new().write(true).open(&fresh).unwrap();
    f.set_modified(now - Duration::from_secs(60)).unwrap();
    let rep = startup_sweep_at(r, now, &never);
    assert_eq!(
        (rep.removed_output_files, rep.removed_legacy_bg_tokens),
        (1, true)
    );
    assert!(!old.exists() && !r.join("browser-output/empty").exists());
    assert!(fresh.exists() && r.join("runtime/bg-tokens/active.token").exists());
}

#[test]
fn cancelled_hygiene_operations_abort_without_deleting_files() {
    let dir = TempDir::new("cancel");
    let cached = dir.0.join("browser-profile/Cache/entry");
    let legacy = dir.0.join("bg-tokens/stale.token");
    put(&cached, 16);
    put(&legacy, 16);
    let stopped = || true;
    assert_eq!(cleanup_files_cancellable(&dir.0, &stopped), 0);
    assert_eq!(
        startup_sweep_cancellable(&dir.0, &stopped),
        SweepReport::default()
    );
    assert_eq!(inspect_storage_cancellable(&dir.0, &stopped).total_bytes, 0);
    assert!(cached.exists() && legacy.exists());
}

#[cfg(unix)]
#[test]
fn skips_symlinks_and_rejects_parent_dir_trailing_slash_and_ancestor_symlinks() {
    use std::os::unix::fs::symlink;
    let (dir, out) = (TempDir::new("sym"), TempDir::new("out"));
    let (root, victim, now) = (&dir.0, out.0.join("secret.dat"), SystemTime::now());
    put(&victim, 999);
    put(&out.0.join("CacheStorage/keep.dat"), 77);
    fs::create_dir_all(root.join("browser-profile")).unwrap();
    fs::create_dir_all(root.join("browser-output")).unwrap();
    for (src, dst) in [
        (&out.0, "browser-profile/Cache"),
        (&out.0, "browser-profile/Service Worker"),
        (&out.0, "bg-tokens"),
        (&victim, "browser-output/link.png"),
    ] {
        symlink(src, root.join(dst)).unwrap();
    }
    assert_eq!(inspect_storage_cancellable(root, &never).total_bytes, 0);
    assert_eq!(
        startup_sweep_at(root, now + Duration::from_secs(30 * 86_400), &never),
        SweepReport::default()
    );
    cleanup_files_cancellable(root, &never);
    let kept = out.0.join("CacheStorage/keep.dat").exists();
    assert!(kept && fs::metadata(&victim).unwrap().len() == 999);
    let dd = root.join("browser-profile/..");
    assert!(resolve_electron_partitions(root, Some(&dd), None).is_empty());
    assert_eq!(cleanup_with_options(&dd, &[], None, now, &never), 0);
    assert_eq!(inspect_with_partitions(&dd, &[], &never).total_bytes, 0);
    let c = out.0.join("real-ud/Partitions/meshagent-browser/Cache/c");
    put(&c, 10);
    let anc = dir.0.join("sym-anc");
    symlink(&out.0, &anc).unwrap();
    let sl = PathBuf::from(format!("{}/", anc.display()));
    assert!(!is_safe_root_dir(&sl) && !is_safe_root_dir(Path::new("rel/dir")));
    assert!(resolve_electron_partitions(root, Some(&sl), None).is_empty());
    assert_eq!(startup_sweep_at(&sl, now, &never), SweepReport::default());
    assert_eq!(cleanup_with_options(&sl, &[], None, now, &never), 0);
    assert!(c.exists());
    assert!(resolve_electron_partitions(root, Some(&anc.join("real-ud")), None).is_empty());
    assert!(
        root.join("bg-tokens")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
}
