//! `fs_util` 独占锁、软链/硬链防护、fd 级权限收敛与跨平台打开标志单测。

use super::*;

#[test]
fn data_dir_lock_is_exclusive_and_reacquirable_after_drop() {
    let dir = std::env::temp_dir().join(format!("mesh-lock-test-{}", Uuid::new_v4()));
    let first = acquire_data_dir_lock(&dir).unwrap();
    let err = acquire_data_dir_lock(&dir)
        .err()
        .expect("重复加锁必须被拒绝");
    assert!(err.contains("占用"), "错误应提示占用: {err}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let m = fs::metadata(dir.join(HUB_LOCK_FILE)).unwrap().permissions();
        assert_eq!(m.mode() & 0o777, 0o600);
    }
    drop(first);
    let second = acquire_data_dir_lock(&dir).unwrap();
    drop(second);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn rejects_symlink_targets_for_private_write_and_tighten() {
    let dir = std::env::temp_dir().join(format!("mesh-fsutil-sym-{}", Uuid::new_v4()));
    ensure_private_dir(&dir).unwrap();
    let (victim, link) = (dir.join("victim.txt"), dir.join("link.txt"));
    fs::write(&victim, b"orig").unwrap();
    std::os::unix::fs::symlink(&victim, &link).unwrap();
    assert!(write_private_atomic(&link, b"bad").is_err());
    assert!(tighten_private_file(&link).is_err());
    assert!(remove_verified_file(&link).is_err());
    assert!(open_regular_readonly(&link).is_err());
    let (real_sub, dir_link) = (dir.join("real"), dir.join("symdir"));
    fs::create_dir_all(real_sub.join("existing")).unwrap();
    std::os::unix::fs::symlink(&real_sub, &dir_link).unwrap();
    assert!(ensure_private_dir(&dir_link.join("child")).is_err());
    assert!(ensure_private_dir(&dir_link.join("existing")).is_err());
    assert!(ensure_private_dir(&dir_link.join("..").join("b")).is_err());
    assert!(verify_regular_file_or_missing(&dir_link.join("mesh.db")).is_err());
    assert!(verify_regular_file_or_missing(&dir_link.join("sub").join("mesh.db")).is_err());
    assert!(verify_regular_file_or_missing(&dir_link.join("..").join("mesh.db")).is_err());
    assert_eq!(fs::read(&victim).unwrap(), b"orig");
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn create_dir_atomic_tightens_preexisting_loose_private_dir() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = std::env::temp_dir().join(format!("mesh-fsutil-mode-{}", Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    create_dir_atomic(&dir, true).unwrap();
    let mode = fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn tighten_private_file_uses_fd_and_converges_loose_regular_file() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = std::env::temp_dir().join(format!("mesh-fsutil-fd-{}", Uuid::new_v4()));
    ensure_private_dir(&dir).unwrap();
    let file = dir.join("secret.txt");
    fs::write(&file, b"ok").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    tighten_private_file(&file).unwrap();
    let mode = fs::symlink_metadata(&file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert!(tighten_private_file(&dir.join("missing.txt")).is_ok());
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn rejects_hardlink_targets_for_readonly_tighten_and_lock() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = std::env::temp_dir().join(format!("mesh-fsutil-hl-{}", Uuid::new_v4()));
    ensure_private_dir(&dir).unwrap();
    let (victim, link, lock_dir) = (dir.join("v.txt"), dir.join("h.txt"), dir.join("data"));
    fs::write(&victim, b"keep-untouched").unwrap();
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).unwrap();
    fs::hard_link(&victim, &link).unwrap();
    assert!(open_regular_readonly(&link).is_err() && tighten_private_file(&link).is_err());
    ensure_private_dir(&lock_dir).unwrap();
    fs::hard_link(&victim, lock_dir.join(HUB_LOCK_FILE)).unwrap();
    assert!(acquire_data_dir_lock(&lock_dir).is_err());
    assert_eq!(fs::read(&victim).unwrap(), b"keep-untouched");
    assert_eq!(
        fs::symlink_metadata(&victim).unwrap().permissions().mode() & 0o777,
        0o644
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn open_flags_match_platform_and_reject_unknown_arch() {
    for (os, arch, want) in [
        ("macos", "aarch64", Some(0x0104)),
        ("linux", "mips", Some(0o400_000 | 0o200)),
        ("linux", "sparc64", Some(0o400_000 | 0o40_000)),
        ("linux", "m68k", Some(0o100_000 | 0o4000)),
        ("linux", "x86_64", Some(0o400_000 | 0o4000)),
        ("linux", "unknown-arch", None),
    ] {
        assert_eq!(open_flags_for(os, arch, true), want, "{os}/{arch}");
    }
}
