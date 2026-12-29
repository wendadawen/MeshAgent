//! 同机 Hub 进程路径核验与优雅停机结果状态机单元测试。

use std::cell::Cell;
use std::path::{Path, PathBuf};

use super::{
    PidTerminateOps, TerminateOutcome, equal_paths, parse_lsof_txt_entry, parse_tasklist_pid_alive,
    paths_match_canonical_inner, terminate_pid_with,
};

fn parse_lsof_txt_path(raw: &str) -> Option<PathBuf> {
    parse_lsof_txt_entry(raw).map(|entry| entry.path)
}

fn paths_match_executable_inner(
    observed: &Path,
    expected: &Path,
    strip_deleted: bool,
    ignore_case: bool,
) -> bool {
    let Ok(expected_canon) = std::fs::canonicalize(expected) else {
        return false;
    };
    paths_match_canonical_inner(observed, &expected_canon, strip_deleted, ignore_case)
}

#[test]
fn terminate_pid_reports_accurate_outcome_across_mismatch_exit_and_timeout() {
    let run = |alive_seq: &[bool], first: bool, second: bool, escalate: bool, force_kills: bool| {
        let alive_idx = Cell::new(0usize);
        let killed = Cell::new(false);
        let (mut checks, mut graceful, mut force) = (0, 0, 0);
        let outcome = terminate_pid_with(
            PidTerminateOps {
                matches: || {
                    checks += 1;
                    if checks == 1 { first } else { second }
                },
                send_graceful: || {
                    graceful += 1;
                    true
                },
                wait_exit: || false,
                is_alive: || {
                    if killed.get() && force_kills {
                        return false;
                    }
                    let idx = alive_idx.get();
                    alive_idx.set(idx + 1);
                    alive_seq.get(idx).copied().unwrap_or(true)
                },
                send_force: || {
                    force += 1;
                    killed.set(true);
                },
            },
            escalate,
        );
        (outcome, graceful, force)
    };
    // 早已退出：不发信号，明确返回 AlreadyExited。
    assert_eq!(
        run(&[false], true, true, true, true),
        (TerminateOutcome::AlreadyExited, 0, 0)
    );
    // 首次核验即不匹配（PID 已复用或 .app 被挪移）：不发初始信号也不升级强杀，返回 SkippedMismatch。
    assert_eq!(
        run(&[true, true], false, false, true, true),
        (TerminateOutcome::SkippedMismatch, 0, 0)
    );
    // 首次匹配发优雅信号，超时后重验不匹配且仍存活：不升级强杀，返回 SkippedMismatch。
    assert_eq!(
        run(&[true, true, true], true, false, false, true),
        (TerminateOutcome::SkippedMismatch, 1, 0)
    );
    // 两次核验均匹配且超时仍存活，强杀成功：返回 Stopped。
    assert_eq!(
        run(&[true, true], true, true, false, true),
        (TerminateOutcome::Stopped, 1, 1)
    );
    // 强杀后进程仍未退出：返回 StillAlive。
    assert_eq!(
        run(&[true, true], true, true, false, false),
        (TerminateOutcome::StillAlive, 1, 1)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn macos_executable_candidates_never_trust_spoofable_ps_comm() {
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    let Ok(mut child) = Command::new("/bin/sleep")
        .arg0("/tmp/fake/mesh-server")
        .arg("10")
        .spawn()
    else {
        return;
    };
    let pid = child.id();
    let candidates = super::process_executable_candidates(pid);
    let _ = child.kill();
    let _ = child.wait();

    assert!(
        !candidates
            .iter()
            .any(|c| c.path == Path::new("/tmp/fake/mesh-server")),
        "不应信任可伪造的 argv[0] / ps -o comm=: {candidates:?}"
    );
    assert!(
        candidates.iter().any(|c| c.path == Path::new("/bin/sleep")),
        "lsof 应返回真实映像路径 /bin/sleep: {candidates:?}"
    );
}

#[cfg(unix)]
#[test]
fn missing_expected_bin_never_falls_back_to_filename_match() {
    let current_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return,
    };
    let name = current_exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    assert!(!name.is_empty());
    // 不传 expected_bin 时允许按文件名匹配自身。
    assert!(super::process_matches_server(
        std::process::id(),
        None,
        name
    ));
    // 显式传入不存在的 expected_bin 时必须严格返回 false，禁止回退文件名匹配。
    assert!(!super::process_matches_server(
        std::process::id(),
        Some(Path::new("/nonexistent/dir/mesh-server")),
        name
    ));
}

#[cfg(target_os = "macos")]
#[test]
fn macos_lsof_entry_matches_inode_after_directory_rename() -> Result<(), String> {
    let root = tempfile::tempdir().map_err(|e| e.to_string())?;
    let app_dir = root.path().join("OldApp.app");
    std::fs::create_dir_all(&app_dir).map_err(|e| e.to_string())?;
    let bin = app_dir.join("sleep-copy");
    std::fs::copy("/bin/sleep", &bin).map_err(|e| e.to_string())?;
    // Apple Silicon 要求被复制的 Mach-O 具备合法签名，否则会被 AMFI 立即 SIGKILL。
    let signed = std::process::Command::new("/usr/bin/codesign")
        .args(["-f", "-s", "-"])
        .arg(&bin)
        .output()
        .map_err(|e| e.to_string())?;
    if !signed.status.success() {
        return Err(format!("codesign 失败: {}", signed.status));
    }
    let canon = std::fs::canonicalize(&bin).map_err(|e| e.to_string())?;
    let expected_id = super::file_id_of_path(&canon).ok_or("缺少预期 file_id")?;

    let mut child = std::process::Command::new(&canon)
        .arg("30")
        .spawn()
        .map_err(|e| e.to_string())?;
    let pid = child.id();
    // 等待内核完成 exec 与签名核验（确认进程已映射目标 inode）后再模拟目录交换。
    let ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < ready_deadline {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            return Err(format!("测试子进程提前退出: {status}"));
        }
        if super::process_matches_target(pid, &canon, Some(expected_id)) {
            break;
        }
        std::thread::yield_now();
    }
    assert!(
        super::process_matches_target(pid, &canon, Some(expected_id)),
        "目录交换前应已映射目标 inode"
    );

    // 模拟 macOS 更新时整体目录交换为 .old，并放回另一副本。
    let old_dir = root.path().join("OldApp.app.old");
    std::fs::rename(&app_dir, &old_dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&app_dir).map_err(|e| e.to_string())?;
    std::fs::copy("/bin/sleep", &bin).map_err(|e| e.to_string())?;

    let matched = super::process_matches_target(pid, &canon, Some(expected_id));
    let mismatched_id = super::file_id_of_path(&bin);
    let killed = child.kill();
    let _ = child.wait();
    let _ = killed;

    assert!(matched, "目录交换后应仍凭 inode 识别旧版运行进程");
    assert_ne!(Some(expected_id), mismatched_id, "新副本应有不同 inode");
    Ok(())
}

#[test]
fn parses_lsof_dev_inode_and_path_in_any_order() {
    let sample = "p99\nftxt\ni424242\nD0x100000f\nn/Applications/MeshAgent.app.old/Contents/MacOS/mesh-server\nftxt\ni11\nD0x2\nn/usr/lib/dyld\n";
    let entry = super::parse_lsof_txt_entry(sample);
    assert!(entry.is_some());
    if let Some(entry) = entry {
        assert_eq!(
            entry.path,
            PathBuf::from("/Applications/MeshAgent.app.old/Contents/MacOS/mesh-server")
        );
        #[cfg(unix)]
        assert_eq!(
            entry.file_id,
            Some(super::FileId {
                dev: 0x100000f,
                ino: 424242,
            })
        );
    }
}

#[test]
fn parses_tasklist_csv_pid_liveness_across_locales() {
    assert!(parse_tasklist_pid_alive(
        "\"mesh-server.exe\",\"4242\",\"Console\",\"1\",\"12,340 K\"\r\n",
        4242
    ));
    assert!(!parse_tasklist_pid_alive(
        "\"mesh-server.exe\",\"42420\",\"Console\",\"1\",\"12,340 K\"\r\n",
        4242
    ));
    assert!(!parse_tasklist_pid_alive(
        "INFO: No tasks are running which match the specified criteria.\r\n",
        4242
    ));
    assert!(!parse_tasklist_pid_alive(
        "信息: 没有运行的任务匹配指定标准。\r\n",
        4242
    ));
}

#[test]
fn parses_first_lsof_txt_entry_including_spaces() {
    let sample = "p1234\nftxt\nn/Applications/Mesh Agent.app/Contents/MacOS/mesh-server\nftxt\nn/usr/lib/dyld\n";
    assert_eq!(
        parse_lsof_txt_path(sample),
        Some(PathBuf::from(
            "/Applications/Mesh Agent.app/Contents/MacOS/mesh-server"
        ))
    );
    assert_eq!(parse_lsof_txt_path("p1234\nfcwd\nn/tmp\n"), None);
}

#[test]
fn matches_expected_executable_strictly_and_handles_deleted_suffix() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let embedded = dir.path().join("mesh-server");
    let external = dir.path().join("external-mesh-server");
    std::fs::write(&embedded, b"bin").map_err(|e| e.to_string())?;
    std::fs::write(&external, b"bin").map_err(|e| e.to_string())?;

    assert!(paths_match_executable_inner(
        &embedded, &embedded, false, false
    ));
    assert!(!paths_match_executable_inner(
        &external, &embedded, false, false
    ));
    assert!(!paths_match_executable_inner(
        Path::new("mesh-server"),
        &embedded,
        false,
        false
    ));

    let deleted = PathBuf::from(format!("{} (deleted)", embedded.display()));
    assert!(paths_match_executable_inner(
        &deleted, &embedded, true, false
    ));
    assert!(!paths_match_executable_inner(
        &deleted, &embedded, false, false
    ));

    let upper_name = dir.path().join("MESH-SERVER");
    assert!(paths_match_executable_inner(
        &upper_name,
        &embedded,
        false,
        true
    ));
    assert!(equal_paths(
        Path::new(r"\\?\C:\Program Files\MeshAgent\MESH-SERVER.EXE"),
        Path::new(r"C:\program files\meshagent\mesh-server.exe"),
        true
    ));
    assert!(equal_paths(
        Path::new(r"\\?\UNC\fileserver\share\MeshAgent\MESH-SERVER.EXE"),
        Path::new(r"\\fileserver\share\meshagent\mesh-server.exe"),
        true
    ));
    assert!(!equal_paths(
        Path::new("/tmp/MESH-SERVER"),
        Path::new("/tmp/mesh-server"),
        false
    ));
    Ok(())
}

#[test]
fn backup_bundle_path_matches_only_sibling_backup_with_numeric_pid() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let other_dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let expected_bin = dir
        .path()
        .join("MeshAgent.app/Contents/Resources/bin/mesh-server");
    std::fs::create_dir_all(expected_bin.parent().ok_or("missing parent")?)
        .map_err(|e| e.to_string())?;
    std::fs::write(&expected_bin, b"bin").map_err(|e| e.to_string())?;
    let expected_canon = std::fs::canonicalize(&expected_bin).map_err(|e| e.to_string())?;

    let backup_same = dir
        .path()
        .join(".meshagent-backup-4242.app/Contents/Resources/bin/mesh-server");
    assert!(paths_match_canonical_inner(
        &backup_same,
        &expected_canon,
        false,
        false
    ));
    let backup_with_nonce = dir
        .path()
        .join(".meshagent-backup-4242-98765.app/Contents/Resources/bin/mesh-server");
    assert!(paths_match_canonical_inner(
        &backup_with_nonce,
        &expected_canon,
        false,
        false
    ));
    let backup_deleted = PathBuf::from(format!("{} (deleted)", backup_same.display()));
    assert!(paths_match_canonical_inner(
        &backup_deleted,
        &expected_canon,
        true,
        false
    ));
    assert!(!paths_match_canonical_inner(
        &dir.path()
            .join(".meshagent-backup-evil.app/Contents/Resources/bin/mesh-server"),
        &expected_canon,
        false,
        false
    ));
    assert!(!paths_match_canonical_inner(
        &dir.path()
            .join(".meshagent-backup-4242.app/Contents/MacOS/other"),
        &expected_canon,
        false,
        false
    ));
    assert!(!paths_match_canonical_inner(
        &other_dir
            .path()
            .join(".meshagent-backup-4242.app/Contents/Resources/bin/mesh-server"),
        &expected_canon,
        false,
        false
    ));
    Ok(())
}
