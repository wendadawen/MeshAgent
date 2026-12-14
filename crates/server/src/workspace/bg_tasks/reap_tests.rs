//! 重启核实：仅当 pid 与进程启动标识一致时才回收残留进程组，无法核实时保持安全现状。

use std::os::unix::process::CommandExt;
use std::process::{Child, Command};

use super::recovery::{INTERRUPTED_LOG_NOTE, REAPED_LOG_NOTE};
use super::recovery_tests::{RecoveryHarness, write_snapshot};
use super::store::PersistedTask;
use super::tests::TestDir;
use super::*;

fn spawn_sleeper() -> Result<Child, String> {
    Command::new("/bin/sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .map_err(|e| format!("启动测试进程失败: {e}"))
}

fn stale_cmd(id: &str, pid: u32, pid_start: Option<String>) -> PersistedTask {
    let now = clock::now_ms();
    PersistedTask {
        id: id.into(),
        name: id.into(),
        kind: BgTaskKind::Command,
        command: "sleep 60".into(),
        status: BgTaskStatus::Running,
        pid: Some(pid),
        pid_start,
        exit_code: None,
        started_at: now - 5_000,
        finished_at: None,
        fire_at: None,
        log: String::new(),
        log_truncated: false,
        wake_pending: None,
    }
}

#[tokio::test]
async fn restart_reaps_stale_group_only_when_identity_matches() -> Result<(), String> {
    let data = TestDir::new("reap");
    let mut verified = spawn_sleeper()?;
    let mut stranger = spawn_sleeper()?;
    let start = mesh_execution::start_identity(verified.id())
        .await
        .ok_or("无法取得启动标识")?;
    let pid = verified.id();
    let snapshot = mesh_execution::snapshot_processes()
        .await
        .ok_or("无法取得进程快照")?;
    let row = snapshot
        .iter()
        .find(|p| p.pid == pid)
        .ok_or("缺少组长进程")?;
    assert_eq!(row.pgid, pid);
    assert_eq!(row.started, start);
    assert!(mesh_execution::is_same_group(pid, &start).await);
    write_snapshot(
        data.path(),
        "s1",
        vec![
            stale_cmd("bg-verified", pid, Some(start.clone())),
            // 启动标识不符（pid 被复用的情形）：绝不能误杀。
            stale_cmd(
                "bg-stranger",
                stranger.id(),
                Some("Thu Jan  1 00:00:00 1970".into()),
            ),
        ],
    );

    let h = RecoveryHarness::open(data.path());
    h.mgr.restore(&["s1".into()]).await;

    let status = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || verified.wait()),
    )
    .await
    .map_err(|_| "身份一致的残留进程组应被回收".to_owned())?
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    assert!(!status.success());
    assert!(!mesh_execution::is_same_group(pid, &start).await);
    assert!(
        stranger.try_wait().map_err(|e| e.to_string())?.is_none(),
        "无法核实身份的进程必须保持存活"
    );
    stranger.kill().map_err(|e| e.to_string())?;
    stranger.wait().map_err(|e| e.to_string())?;

    let (reaped_log, _) = h
        .mgr
        .read_log("s1", "bg-verified", 4096)
        .await
        .map_err(|e| e.to_string())?;
    let (kept_log, _) = h
        .mgr
        .read_log("s1", "bg-stranger", 4096)
        .await
        .map_err(|e| e.to_string())?;
    assert!(reaped_log.contains(REAPED_LOG_NOTE));
    assert!(kept_log.contains(INTERRUPTED_LOG_NOTE));
    for task in h.mgr.list("s1").await {
        assert_eq!(task.status, BgTaskStatus::Stopped, "{}", task.id);
        assert!(task.pid.is_none() && task.exit_code.is_none());
    }
    Ok(())
}
