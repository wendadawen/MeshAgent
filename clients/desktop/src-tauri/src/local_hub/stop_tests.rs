//! 同机 Hub 进程路径核验与优雅停机结果状态机单元测试。

use std::cell::Cell;
use std::path::{Path, PathBuf};

use super::{
    PidTerminateOps, TerminateOutcome, equal_paths, parse_lsof_txt_path, parse_tasklist_pid_alive,
    paths_match_executable_inner, terminate_pid_with,
};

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
            .any(|p| p == Path::new("/tmp/fake/mesh-server")),
        "不应信任可伪造的 argv[0] / ps -o comm=: {candidates:?}"
    );
    assert!(
        candidates.iter().any(|p| p == Path::new("/bin/sleep")),
        "lsof 应返回真实映像路径 /bin/sleep: {candidates:?}"
    );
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
