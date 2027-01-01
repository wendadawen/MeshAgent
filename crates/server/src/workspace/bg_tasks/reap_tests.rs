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
        dispatch_id: None,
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

#[tokio::test]
async fn runtime_exited_leader_reaps_orphan_grandchild_holding_stdout() -> Result<(), String> {
    let data = TestDir::new("runtime-orphan");
    let mut h = RecoveryHarness::open(data.path());
    // 子 shell 启动孙子进程 `/bin/sleep 30` 后立即退出，孙子进程仍继承 stdout 管道。
    let info = h
        .mgr
        .spawn_command(
            "s1",
            data.path().to_path_buf(),
            Some("orphan".into()),
            "/bin/sleep 30 & echo $!".into(),
            true,
        )
        .await
        .map_err(|e| e.to_string())?;
    let leader_pid = info.pid.ok_or("缺少组长 PID")?;

    // 等待后台任务收尾并触发完工唤醒（drain_log_pumps 500ms 超时后应清理同 PGID 孙子进程）。
    tokio::time::timeout(Duration::from_secs(5), h.wake_rx.recv())
        .await
        .map_err(|_| "等待孤儿孙子进程任务收尾超时".to_owned())?
        .ok_or("唤醒通道提前关闭")?;

    let (log, _) = h
        .mgr
        .read_log("s1", &info.id, 1024)
        .await
        .map_err(|e| e.to_string())?;
    let grandchild_pid: u32 = log
        .trim()
        .parse()
        .map_err(|e| format!("无法解析孙子进程 PID ({log:?}): {e}"))?;

    // 确认整个进程组及孙子进程已被系统回收（给内核极短调度窗口完成 SIGKILL 回收）。
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let rows = mesh_execution::snapshot_processes()
                .await
                .unwrap_or_default();
            let alive = rows
                .iter()
                .any(|r| r.pgid == leader_pid || r.pid == grandchild_pid);
            if !alive {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| format!("孙子进程 {grandchild_pid} (pgid={leader_pid}) 未被回收"))?;
    Ok(())
}

#[tokio::test]
async fn runtime_exited_leader_reaps_daemon_grandchild_redirected_to_dev_null() -> Result<(), String>
{
    let data = TestDir::new("runtime-daemon-null");
    let mut h = RecoveryHarness::open(data.path());
    // 守护孙子进程彻底关闭/重定向 stdio 到 /dev/null，管道立即 EOF（drain_log_pumps 返回 true），仍须无条件回收。
    let info = h
        .mgr
        .spawn_command(
            "s1",
            data.path().to_path_buf(),
            Some("daemon-null".into()),
            "/bin/sleep 30 </dev/null >/dev/null 2>&1 & echo $!".into(),
            true,
        )
        .await
        .map_err(|e| e.to_string())?;
    let leader_pid = info.pid.ok_or("缺少组长 PID")?;

    tokio::time::timeout(Duration::from_secs(5), h.wake_rx.recv())
        .await
        .map_err(|_| "等待守护子进程任务收尾超时".to_owned())?
        .ok_or("唤醒通道提前关闭")?;

    let (log, _) = h
        .mgr
        .read_log("s1", &info.id, 1024)
        .await
        .map_err(|e| e.to_string())?;
    let daemon_pid: u32 = log
        .trim()
        .parse()
        .map_err(|e| format!("无法解析守护子进程 PID ({log:?}): {e}"))?;

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let rows = mesh_execution::snapshot_processes()
                .await
                .unwrap_or_default();
            if !rows
                .iter()
                .any(|r| r.pgid == leader_pid || r.pid == daemon_pid)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| format!("重定向 >/dev/null 的守护子进程 {daemon_pid} 未被回收"))?;
    Ok(())
}

#[tokio::test]
async fn restore_reaps_orphan_commands_from_archived_inactive_session_snapshots()
-> Result<(), String> {
    let data = TestDir::new("reap-inactive");
    let mut orphan = spawn_sleeper()?;
    let pid = orphan.id();
    let start = mesh_execution::start_identity(pid)
        .await
        .ok_or("无法取得孤儿进程启动标识")?;
    write_snapshot(
        data.path(),
        "s-archived",
        vec![stale_cmd("bg-archived-orphan", pid, Some(start.clone()))],
    );

    let h = RecoveryHarness::open(data.path());
    // s-archived 不在活跃会话列表中：restore 应先回收已核实孤儿进程组，再删除残留快照文件。
    h.mgr.restore(&["s-active".into()]).await;

    let status = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || orphan.wait()),
    )
    .await
    .map_err(|_| "归档会话残留快照中的孤儿进程组应被回收".to_owned())?
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    assert!(!status.success());
    assert!(!super::recovery_tests::snapshot_file(data.path(), "s-archived").exists());
    assert!(h.mgr.list("s-archived").await.is_empty());
    Ok(())
}

#[test]
fn collect_unreused_group_descendants_skips_when_leader_pid_is_reused() {
    let rows = mesh_execution::parse_process_snapshot(
        "500 1 999 0.0 1024 00:01 Sat Dec 5 13:34:05 2026 reused_proc\n\
         501 1 500 0.0 1024 00:01 Sat Dec 5 13:34:05 2026 stale_row\n",
    );
    assert!(
        task::collect_unreused_group_descendants(500, &rows).is_empty(),
        "快照中存在 pid == leader_pid 说明已被复用，绝不能查杀"
    );

    let unreused = mesh_execution::parse_process_snapshot(
        "501 1 500 0.0 1024 00:01 Sat Dec 5 13:34:05 2026 daemon_a\n\
         502 1 500 0.0 1024 00:01 Sat Dec 5 13:34:06 2026 daemon_b\n\
         600 1 600 0.0 1024 00:01 Sat Dec 5 13:34:06 2026 other\n",
    );
    assert_eq!(
        task::collect_unreused_group_descendants(500, &unreused),
        vec![
            (501, "Sat Dec 5 13:34:05 2026".to_owned()),
            (502, "Sat Dec 5 13:34:06 2026".to_owned()),
        ]
    );
}
