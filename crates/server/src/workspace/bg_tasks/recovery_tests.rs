use std::path::{Path, PathBuf};

use tokio::sync::mpsc;

use super::recovery::INTERRUPTED_LOG_NOTE;
use super::store::{MAX_PERSISTED_LOG_BYTES, PersistedTask, SNAPSHOT_VERSION, SessionSnapshot};
use super::tests::TestDir;
use super::*;
use crate::workspace::external_files;

struct RecoveryHarness {
    mgr: Arc<BackgroundTaskManager>,
    wake_rx: mpsc::UnboundedReceiver<BgWakeNotice>,
}

impl RecoveryHarness {
    fn open(data_dir: &Path) -> Self {
        let (tx, _ev_rx) = broadcast::channel(32);
        let mgr = BackgroundTaskManager::new(tx, data_dir.to_path_buf());
        let (wake_tx, wake_rx) = mpsc::unbounded_channel();
        let mgr_cb = Arc::downgrade(&mgr);
        mgr.set_wake_callback(Arc::new(move |n| {
            assert!(
                mgr_cb
                    .upgrade()
                    .expect("管理器应存活")
                    .tasks
                    .try_lock()
                    .is_ok(),
                "恢复唤醒回调不应持有全局任务表锁"
            );
            let _ = wake_tx.send(n);
        }));
        Self { mgr, wake_rx }
    }

    async fn recv_wake(&mut self) -> Result<BgWakeNotice, String> {
        tokio::time::timeout(Duration::from_secs(3), self.wake_rx.recv())
            .await
            .map_err(|_| "等待恢复唤醒超时".to_owned())?
            .ok_or_else(|| "唤醒通道关闭".to_owned())
    }
}

fn snapshot_file(data_dir: &Path, session_id: &str) -> PathBuf {
    data_dir
        .join("runtime")
        .join("bg-tasks")
        .join(format!("{session_id}.json"))
}

fn write_snapshot(data_dir: &Path, session_id: &str, tasks: Vec<PersistedTask>) {
    let dir = data_dir.join("runtime").join("bg-tasks");
    std::fs::create_dir_all(&dir).expect("创建快照目录失败");
    let snap = SessionSnapshot {
        version: SNAPSHOT_VERSION,
        session_id: session_id.to_owned(),
        tasks,
    };
    let payload = serde_json::to_vec(&snap).expect("序列化快照失败");
    std::fs::write(snapshot_file(data_dir, session_id), payload).expect("写入快照失败");
}

#[tokio::test]
async fn snapshots_stay_in_protected_runtime_dir_and_isolate_sessions() -> Result<(), String> {
    let data = TestDir::new("protected");
    let work = TestDir::new("protected-work");
    let mut h1 = RecoveryHarness::open(data.path());

    let done = h1
        .mgr
        .spawn_command(
            "s1",
            work.path().to_path_buf(),
            Some("回显".into()),
            "echo isolated_secret_s1".into(),
            true,
        )
        .await
        .map_err(|e| e.to_string())?;
    let _ = h1.recv_wake().await?;

    let path = snapshot_file(data.path(), "s1");
    assert!(path.is_file(), "快照应落盘到受保护 runtime/bg-tasks 目录");
    let canon_path = std::fs::canonicalize(&path).map_err(|e| e.to_string())?;
    assert!(
        external_files::is_sensitive_path(&canon_path, data.path()),
        "工作区外部文件策略必须拦截后台任务快照"
    );

    // 跨会话无法读取 s1 的恢复日志；重启后 s1 可读日志且不重跑也不重复唤醒。
    h1.mgr.shutdown_handle().notify_waiters();
    let mut h2 = RecoveryHarness::open(data.path());
    h2.mgr.restore(&["s1".into(), "s2".into()]).await;

    assert!(
        h2.wake_rx.try_recv().is_err(),
        "已完成命令重启后不应重复唤醒"
    );
    let (log, _) = h2
        .mgr
        .read_log("s1", &done.id, 4096)
        .await
        .map_err(|e| e.to_string())?;
    assert!(log.contains("isolated_secret_s1"));
    assert!(matches!(
        h2.mgr.read_log("s2", &done.id, 4096).await,
        Err(WorkspaceError::NotFound(_))
    ));

    #[cfg(target_os = "macos")]
    {
        let probe = h2
            .mgr
            .spawn_command(
                "s2",
                work.path().to_path_buf(),
                Some("越权探针".into()),
                format!("cat '{}'", path.display()),
                true,
            )
            .await
            .map_err(|e| e.to_string())?;
        let notice = h2.recv_wake().await?;
        assert!(
            !notice.message.contains("isolated_secret_s1"),
            "受限子进程绝不能读取受保护快照: {}",
            notice.message
        );
        let list = h2.mgr.list("s2").await;
        let item = list
            .iter()
            .find(|t| t.id == probe.id)
            .ok_or("未找到探针任务")?;
        assert_eq!(item.status, BgTaskStatus::Failed);
    }

    Ok(())
}

#[tokio::test]
async fn overdue_timer_wakes_once_with_marker_and_never_replays() -> Result<(), String> {
    let data = TestDir::new("overdue");
    let now = Utc::now().timestamp_millis();
    write_snapshot(
        data.path(),
        "s1",
        vec![PersistedTask {
            id: "tmr-overdue1".into(),
            name: "巡检提醒".into(),
            kind: BgTaskKind::Timer,
            command: "核对构建状态".into(),
            status: BgTaskStatus::Running,
            pid: None,
            exit_code: None,
            started_at: now - 120_000,
            finished_at: None,
            fire_at: Some(now - 65_000),
            log: String::new(),
            log_truncated: false,
        }],
    );

    let mut h1 = RecoveryHarness::open(data.path());
    h1.mgr.restore(&["s1".into()]).await;

    let notice = h1.recv_wake().await?;
    assert_eq!(notice.session_id, "s1");
    assert!(notice.message.contains("已逾期"));
    assert!(notice.message.contains("tmr-overdue1"));
    assert!(notice.message.contains("核对构建状态"));
    assert!(h1.wake_rx.try_recv().is_err(), "逾期定时器只能补发一次");

    let list = h1.mgr.list("s1").await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].status, BgTaskStatus::Completed);
    assert!(list[0].finished_at.is_some());
    assert!(list[0].log_preview.contains("已逾期"));

    // 同一实例二次调用 restore 或重启新实例后，均不得重复补发。
    h1.mgr.restore(&["s1".into()]).await;
    assert!(h1.wake_rx.try_recv().is_err());

    let mut h2 = RecoveryHarness::open(data.path());
    h2.mgr.restore(&["s1".into()]).await;
    assert!(h2.wake_rx.try_recv().is_err(), "重启后已补发定时器不得重放");
    assert_eq!(h2.mgr.list("s1").await[0].status, BgTaskStatus::Completed);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn future_timer_survives_restart_while_cancelled_and_archived_never_revive()
-> Result<(), String> {
    let data = TestDir::new("future-cancel-archive");
    let h1 = RecoveryHarness::open(data.path());

    let kept = h1
        .mgr
        .schedule_timer_duration(
            "s1",
            Some("待触发".into()),
            Duration::from_secs(10),
            "到点提醒".into(),
        )
        .await
        .map_err(|e| e.to_string())?;
    let cancelled = h1
        .mgr
        .schedule_timer_duration(
            "s1",
            Some("已取消".into()),
            Duration::from_secs(10),
            "不要唤醒".into(),
        )
        .await
        .map_err(|e| e.to_string())?;
    let _archived = h1
        .mgr
        .schedule_timer_duration(
            "s-arch",
            Some("归档会话".into()),
            Duration::from_secs(10),
            "归档后绝不唤醒".into(),
        )
        .await
        .map_err(|e| e.to_string())?;

    let stopped = h1
        .mgr
        .stop("s1", &cancelled.id)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(stopped.status, BgTaskStatus::Stopped);

    // 模拟 Hub 停机（s-arch 未走 stop_for_session，但在重启时的活跃会话列表中已被归档排除）。
    h1.mgr.shutdown_handle().notify_waiters();
    tokio::task::yield_now().await;

    let mut h2 = RecoveryHarness::open(data.path());
    h2.mgr.restore(&["s1".into()]).await;

    assert!(
        !snapshot_file(data.path(), "s-arch").exists(),
        "已归档会话的残留快照应在恢复时清理"
    );
    assert!(h2.mgr.list("s-arch").await.is_empty());

    let s1_tasks = h2.mgr.list("s1").await;
    assert_eq!(s1_tasks.len(), 2);
    let kept_now = s1_tasks
        .iter()
        .find(|t| t.id == kept.id)
        .ok_or("未恢复待触发定时器")?;
    let cancelled_now = s1_tasks
        .iter()
        .find(|t| t.id == cancelled.id)
        .ok_or("未保留已取消定时器记录")?;
    assert_eq!(kept_now.status, BgTaskStatus::Running);
    assert_eq!(cancelled_now.status, BgTaskStatus::Stopped);

    tokio::time::advance(Duration::from_secs(11)).await;
    let notice = h2.recv_wake().await?;
    assert_eq!(notice.session_id, "s1");
    assert!(notice.message.contains(&kept.id));
    assert!(notice.message.contains("到点提醒"));
    assert!(
        !notice.message.contains("已逾期"),
        "按时恢复到点的定时器不应标逾期"
    );

    tokio::time::advance(Duration::from_secs(20)).await;
    assert!(
        h2.wake_rx.try_recv().is_err(),
        "已取消或已归档定时器不得唤醒"
    );
    Ok(())
}

#[tokio::test]
async fn running_command_is_marked_interrupted_without_rerun_or_pid_kill() -> Result<(), String> {
    let data = TestDir::new("cmd-interrupt");
    let marker = data.path().join("rerun-marker.txt");
    let now = Utc::now().timestamp_millis();

    // 故意填入当前测试进程自身 PID，验证恢复绝不按旧 PID 发信号，也绝不重新执行命令。
    write_snapshot(
        data.path(),
        "s1",
        vec![PersistedTask {
            id: "bg-stale1".into(),
            name: "长跑构建".into(),
            kind: BgTaskKind::Command,
            command: format!("echo should_not_run > '{}'", marker.display()),
            status: BgTaskStatus::Running,
            pid: Some(std::process::id()),
            exit_code: None,
            started_at: now - 30_000,
            finished_at: None,
            fire_at: None,
            log: "step 1 done\n".into(),
            log_truncated: false,
        }],
    );

    let mut h = RecoveryHarness::open(data.path());
    h.mgr.restore(&["s1".into()]).await;

    assert!(!marker.exists(), "重启恢复绝不能重跑遗留命令");
    assert!(h.wake_rx.try_recv().is_err(), "中断命令恢复不应误发唤醒");

    let tasks = h.mgr.list("s1").await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].status, BgTaskStatus::Stopped);
    assert_eq!(tasks[0].pid, None);
    assert!(tasks[0].finished_at.is_some());
    assert!(tasks[0].log_preview.contains("Hub 重启中断"));

    let (log, _) = h
        .mgr
        .read_log("s1", "bg-stale1", 4096)
        .await
        .map_err(|e| e.to_string())?;
    assert!(log.contains("step 1 done"));
    assert!(log.contains(INTERRUPTED_LOG_NOTE));
    Ok(())
}

#[tokio::test]
async fn stop_for_session_removes_snapshot_and_corrupt_or_oversized_inputs_are_bounded()
-> Result<(), String> {
    let data = TestDir::new("bounds-and-cleanup");
    let dir = data.path().join("runtime").join("bg-tasks");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    // 放入残留临时文件、损坏 JSON 与越界任务数量的快照。
    let stale_tmp = dir.join(".s1.999.1.tmp");
    std::fs::write(&stale_tmp, b"partial").map_err(|e| e.to_string())?;
    std::fs::write(dir.join("corrupt.json"), b"{not json").map_err(|e| e.to_string())?;

    let now = Utc::now().timestamp_millis();
    let big_log = "中文日志行\n".repeat(12_000);
    assert!(big_log.len() > MAX_PERSISTED_LOG_BYTES);

    let mut many_tasks = Vec::new();
    for i in 0..(MAX_FINISHED_PER_SESSION + 5) {
        many_tasks.push(PersistedTask {
            id: format!("bg-fin-{i}"),
            name: format!("历史-{i}"),
            kind: BgTaskKind::Command,
            command: "echo ok".into(),
            status: BgTaskStatus::Completed,
            pid: None,
            exit_code: Some(0),
            started_at: now - 10_000 + i as i64,
            finished_at: Some(now - 9_000 + i as i64),
            fire_at: None,
            log: if i == MAX_FINISHED_PER_SESSION + 4 {
                big_log.clone()
            } else {
                "ok\n".into()
            },
            log_truncated: false,
        });
    }
    write_snapshot(data.path(), "s1", many_tasks);

    let h = RecoveryHarness::open(data.path());
    h.mgr.restore(&["s1".into(), "corrupt".into()]).await;

    assert!(!stale_tmp.exists(), "恢复时应清理遗留 .tmp 文件");
    assert!(h.mgr.list("corrupt").await.is_empty());

    let restored = h.mgr.list("s1").await;
    assert_eq!(restored.len(), MAX_FINISHED_PER_SESSION);

    let latest_id = format!("bg-fin-{}", MAX_FINISHED_PER_SESSION + 4);
    let (tail, truncated) = h
        .mgr
        .read_log("s1", &latest_id, 65_536)
        .await
        .map_err(|e| e.to_string())?;
    assert!(truncated, "超长日志落盘后应标记截断");
    assert!(tail.contains("中文日志行"));

    let disk_bytes = std::fs::metadata(snapshot_file(data.path(), "s1"))
        .map_err(|e| e.to_string())?
        .len();
    assert!(disk_bytes < 256 * 1024, "快照应受单任务与总条数上限约束");

    h.mgr.stop_for_session("s1").await;
    assert!(
        !snapshot_file(data.path(), "s1").exists(),
        "归档清理后应立即删除该会话快照文件"
    );
    Ok(())
}
