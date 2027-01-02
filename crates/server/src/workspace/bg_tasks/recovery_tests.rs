use std::path::{Path, PathBuf};

use tokio::sync::mpsc;

use super::recovery::INTERRUPTED_LOG_NOTE;
use super::store::{
    MAX_PERSISTED_LOG_BYTES, MAX_SNAPSHOT_BYTES, PersistedTask, SNAPSHOT_VERSION, SessionSnapshot,
    SnapshotStore,
};
use super::tests::TestDir;
use super::*;
use crate::workspace::external_files;

pub(super) struct RecoveryHarness {
    pub(super) mgr: Arc<BackgroundTaskManager>,
    pub(super) wake_rx: mpsc::UnboundedReceiver<BgWakeNotice>,
}

impl RecoveryHarness {
    pub(super) fn open(data_dir: &Path) -> Self {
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
            Box::pin(std::future::ready(Ok(())))
        }));
        Self { mgr, wake_rx }
    }

    pub(super) async fn recv_wake(&mut self) -> Result<BgWakeNotice, String> {
        tokio::time::timeout(Duration::from_secs(3), self.wake_rx.recv())
            .await
            .map_err(|_| "等待恢复唤醒超时".to_owned())?
            .ok_or_else(|| "唤醒通道关闭".to_owned())
    }
}

pub(super) fn snapshot_file(data_dir: &Path, session_id: &str) -> PathBuf {
    data_dir
        .join("runtime")
        .join("bg-tasks")
        .join(format!("{session_id}.json"))
}

pub(super) fn write_snapshot(data_dir: &Path, session_id: &str, tasks: Vec<PersistedTask>) {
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
    assert!(external_files::is_sensitive_path(&canon_path, data.path()));

    tokio::time::timeout(Duration::from_secs(3), h1.mgr.shutdown())
        .await
        .map_err(|e| e.to_string())?;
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
        Err(WorkspaceError::TaskNotFound(_))
    ));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn restart_reconciles_running_cmd_overdue_future_cancelled_and_archived() -> Result<(), String>
{
    let data = TestDir::new("reconcile");
    let marker = data.path().join("no-rerun.txt");
    let now = crate::util::now_ms();

    // s1 同时包含：遗留运行中命令（旧 PID 为本进程）、逾期定时器、未来定时器、已取消定时器；s-arch 为归档会话。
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
            "不唤醒".into(),
        )
        .await
        .map_err(|e| e.to_string())?;
    let _ = h1
        .mgr
        .stop("s1", &cancelled.id)
        .await
        .map_err(|e| e.to_string())?;
    let _ = h1
        .mgr
        .schedule_timer_duration(
            "s-arch",
            Some("归档".into()),
            Duration::from_secs(10),
            "绝不唤醒".into(),
        )
        .await
        .map_err(|e| e.to_string())?;
    tokio::time::timeout(Duration::from_secs(3), h1.mgr.shutdown())
        .await
        .map_err(|e| e.to_string())?;

    // 向 s1 快照补充遗留运行中命令与已逾期定时器，一并验证重启核实。
    let mut snap: SessionSnapshot = serde_json::from_slice(
        &std::fs::read(snapshot_file(data.path(), "s1")).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    snap.tasks.push(PersistedTask {
        dispatch_id: None,
        id: "bg-stale1".into(),
        name: "长跑构建".into(),
        kind: BgTaskKind::Command,
        command: format!("echo ran > '{}'", marker.display()),
        status: BgTaskStatus::Running,
        pid: Some(std::process::id()),
        pid_start: None,
        exit_code: None,
        started_at: now - 30_000,
        finished_at: None,
        fire_at: None,
        log: "step 1 done\n".into(),
        log_truncated: false,
        wake_pending: None,
        resume: None,
    });
    snap.tasks.push(PersistedTask {
        dispatch_id: None,
        id: "tmr-overdue1".into(),
        name: "巡检提醒".into(),
        kind: BgTaskKind::Timer,
        command: "核对构建状态".into(),
        status: BgTaskStatus::Running,
        pid: None,
        pid_start: None,
        exit_code: None,
        started_at: now - 120_000,
        finished_at: None,
        fire_at: Some(now - 65_000),
        log: String::new(),
        log_truncated: false,
        wake_pending: None,
        resume: None,
    });
    write_snapshot(data.path(), "s1", snap.tasks);

    let mut h2 = RecoveryHarness::open(data.path());
    h2.mgr.restore(&["s1".into()]).await;

    assert!(!snapshot_file(data.path(), "s-arch").exists());
    assert!(h2.mgr.list("s-arch").await.is_empty());
    assert!(!marker.exists(), "重启恢复绝不能重跑遗留命令");

    let overdue = h2.recv_wake().await?;
    assert_eq!(overdue.session_id, "s1");
    assert!(overdue.message.contains("已逾期") && overdue.message.contains("核对构建状态"));
    assert!(h2.wake_rx.try_recv().is_err(), "逾期定时器只能补发一次");

    let list = h2.mgr.list("s1").await;
    let stale = list
        .iter()
        .find(|t| t.id == "bg-stale1")
        .ok_or("缺少中断命令")?;
    assert_eq!(stale.status, BgTaskStatus::Stopped);
    assert_eq!(stale.pid, None);
    let (stale_log, _) = h2
        .mgr
        .read_log("s1", "bg-stale1", 4096)
        .await
        .map_err(|e| e.to_string())?;
    assert!(stale_log.contains("step 1 done") && stale_log.contains(INTERRUPTED_LOG_NOTE));
    assert_eq!(
        list.iter()
            .find(|t| t.id == "tmr-overdue1")
            .map(|t| t.status),
        Some(BgTaskStatus::Completed)
    );
    assert_eq!(
        list.iter().find(|t| t.id == cancelled.id).map(|t| t.status),
        Some(BgTaskStatus::Stopped)
    );
    assert_eq!(
        list.iter().find(|t| t.id == kept.id).map(|t| t.status),
        Some(BgTaskStatus::Running)
    );

    // 二次 restore 不重放逾期唤醒；推进虚拟时钟后未来定时器按时触发且不标逾期。
    h2.mgr.restore(&["s1".into()]).await;
    assert!(h2.wake_rx.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(11)).await;
    let on_time = h2.recv_wake().await?;
    assert!(on_time.message.contains(&kept.id) && !on_time.message.contains("已逾期"));
    tokio::time::advance(Duration::from_secs(20)).await;
    assert!(h2.wake_rx.try_recv().is_err());

    // 二次重启后已补发逾期定时器与已取消定时器均不重放。
    // 回调收到通知后还有一次投递确认回写，重启必须等旧实例完成优雅停机。
    tokio::time::timeout(Duration::from_secs(3), h2.mgr.shutdown())
        .await
        .map_err(|e| e.to_string())?;
    let mut h3 = RecoveryHarness::open(data.path());
    h3.mgr.restore(&["s1".into()]).await;
    assert!(h3.wake_rx.try_recv().is_err());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn persist_failure_rejects_create_cancel_and_suppresses_unpersisted_wake()
-> Result<(), String> {
    // 1. 路径类型冲突（runtime 为普通文件）：创建定时器与后台命令均必须失败且不留内存态。
    let conflict = TestDir::new("conflict-create");
    let work = TestDir::new("conflict-work");
    std::fs::write(conflict.path().join("runtime"), b"not-a-dir").map_err(|e| e.to_string())?;
    let mut hc = RecoveryHarness::open(conflict.path());
    assert!(matches!(
        hc.mgr
            .schedule_timer_duration(
                "s1",
                Some("失败定时".into()),
                Duration::from_millis(50),
                "不应唤醒".into()
            )
            .await,
        Err(WorkspaceError::Io(_))
    ));
    assert!(hc.mgr.list("s1").await.is_empty());
    tokio::time::advance(Duration::from_millis(100)).await;
    assert!(hc.wake_rx.try_recv().is_err());
    assert!(matches!(
        hc.mgr
            .spawn_command(
                "s1",
                work.path().to_path_buf(),
                Some("失败命令".into()),
                "echo hi".into(),
                false
            )
            .await,
        Err(WorkspaceError::Io(_))
    ));
    assert!(hc.mgr.list("s1").await.is_empty());

    // 2. 取消与到点完成落盘失败（将 s1.json 替换为同名目录）：取消报错且不改状态；到点不回调。
    let fail_dir = TestDir::new("conflict-stop-due");
    let mut hf = RecoveryHarness::open(fail_dir.path());
    let t = hf
        .mgr
        .schedule_timer_duration(
            "s1",
            Some("冲突定时".into()),
            Duration::from_millis(50),
            "未落盘禁唤醒".into(),
        )
        .await
        .map_err(|e| e.to_string())?;
    let t_ref = hf
        .mgr
        .find_task("s1", &t.id)
        .await
        .map_err(|e| e.to_string())?;
    let snap_path = snapshot_file(fail_dir.path(), "s1");
    std::fs::remove_file(&snap_path).map_err(|e| e.to_string())?;
    std::fs::create_dir(&snap_path).map_err(|e| e.to_string())?;

    assert!(matches!(
        hf.mgr.stop("s1", &t.id).await,
        Err(WorkspaceError::Io(_))
    ));
    assert_eq!(hf.mgr.list("s1").await[0].status, BgTaskStatus::Running);

    tokio::time::advance(Duration::from_millis(100)).await;
    tokio::time::timeout(Duration::from_secs(2), t_ref.cancel.closed())
        .await
        .map_err(|_| "等待落盘失败定时器协程退出超时".to_owned())?;
    assert!(
        hf.wake_rx.try_recv().is_err(),
        "完成态未落盘时绝不能触发唤醒回调"
    );
    let after_due = hf.mgr.list("s1").await;
    assert_eq!(after_due[0].status, BgTaskStatus::Failed);
    let (due_log, _) = hf
        .mgr
        .read_log("s1", &t.id, 4096)
        .await
        .map_err(|e| e.to_string())?;
    assert!(due_log.contains("状态落盘失败"));
    assert!(due_log.contains("未发送唤醒通知"));
    assert!(
        hf.mgr.ensure_capacity("s1").await.is_ok(),
        "运行槽位应已释放"
    );

    // 3. 逾期恢复落盘失败（只读目录阻止原子写）：绝不补发未落盘的逾期唤醒。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ro = TestDir::new("ro-restore");
        let now = crate::util::now_ms();
        write_snapshot(
            ro.path(),
            "s1",
            vec![PersistedTask {
                dispatch_id: None,
                id: "tmr-ro".into(),
                name: "只读逾期".into(),
                kind: BgTaskKind::Timer,
                command: "不应在落盘失败时补发".into(),
                status: BgTaskStatus::Running,
                pid: None,
                pid_start: None,
                exit_code: None,
                started_at: now - 60_000,
                finished_at: None,
                fire_at: Some(now - 30_000),
                log: String::new(),
                log_truncated: false,
                wake_pending: None,
                resume: None,
            }],
        );
        let bg_dir = ro.path().join("runtime").join("bg-tasks");
        let ro_snap = snapshot_file(ro.path(), "s1");
        let before = std::fs::read(&ro_snap).map_err(|e| e.to_string())?;
        std::fs::set_permissions(&bg_dir, std::fs::Permissions::from_mode(0o500))
            .map_err(|e| e.to_string())?;
        let mut hro = RecoveryHarness::open(ro.path());
        hro.mgr.restore(&["s1".into()]).await;
        let _ = std::fs::set_permissions(&bg_dir, std::fs::Permissions::from_mode(0o700));
        assert!(
            hro.wake_rx.try_recv().is_err(),
            "逾期恢复未落盘时绝不能补发唤醒"
        );
        assert!(hro.mgr.list("s1").await.is_empty());
        assert_eq!(
            std::fs::read(&ro_snap).map_err(|e| e.to_string())?,
            before,
            "写入失败时必须完整保留原有快照"
        );
    }
    Ok(())
}

#[tokio::test]
async fn symlink_dir_and_size_bounds_are_enforced_for_read_write_and_delete() -> Result<(), String>
{
    // 1. 软链目录绝不 chmod，也绝不经软链删除外部文件。
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let data = TestDir::new("symlink-data");
        let decoy = TestDir::new("symlink-decoy");
        std::fs::set_permissions(decoy.path(), std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        let decoy_file = decoy.path().join("s1.json");
        let decoy_tmp = decoy.path().join(".s1.1.tmp");
        std::fs::write(&decoy_file, b"{}").map_err(|e| e.to_string())?;
        std::fs::write(&decoy_tmp, b"tmp").map_err(|e| e.to_string())?;
        std::fs::create_dir_all(data.path().join("runtime")).map_err(|e| e.to_string())?;
        symlink(decoy.path(), data.path().join("runtime").join("bg-tasks"))
            .map_err(|e| e.to_string())?;

        let h = RecoveryHarness::open(data.path());
        assert!(matches!(
            h.mgr
                .schedule_timer_duration(
                    "s1",
                    Some("软链".into()),
                    Duration::from_secs(10),
                    "拒绝".into()
                )
                .await,
            Err(WorkspaceError::Io(_))
        ));
        h.mgr.stop_for_session("s1").await;
        h.mgr.restore(&[]).await;

        let mode = std::fs::metadata(decoy.path())
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755, "不得对软链指向目录执行 chmod");
        assert!(
            decoy_file.is_file() && decoy_tmp.is_file(),
            "不得经软链删除外部文件"
        );
    }

    // 2. 写前与读时共用同一大小限额，并验证超长日志/任务条数上限与临时/损坏文件清理。
    let data = TestDir::new("bounds");
    let store = SnapshotStore::new(data.path());
    let oversized = SessionSnapshot {
        version: SNAPSHOT_VERSION,
        session_id: "s-big".into(),
        tasks: vec![PersistedTask {
            dispatch_id: None,
            id: "bg-huge".into(),
            name: "超大".into(),
            kind: BgTaskKind::Command,
            command: "x".repeat(MAX_SNAPSHOT_BYTES + 64),
            status: BgTaskStatus::Completed,
            pid: None,
            pid_start: None,
            exit_code: Some(0),
            started_at: 1,
            finished_at: Some(2),
            fire_at: None,
            log: String::new(),
            log_truncated: false,
            wake_pending: None,
            resume: None,
        }],
    };
    assert!(
        store
            .write_or_remove_sync("s-big", Some(&oversized))
            .is_err()
    );
    assert!(
        !snapshot_file(data.path(), "s-big").exists(),
        "超限必须在写前拦截"
    );

    let dir = data.path().join("runtime").join("bg-tasks");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let huge_file = dir.join("huge.json");
    std::fs::write(&huge_file, vec![b' '; MAX_SNAPSHOT_BYTES + 1]).map_err(|e| e.to_string())?;
    assert!(store.load_session_sync("huge", &huge_file).is_none());

    let stale_tmp = dir.join(".s1.999.1.tmp");
    std::fs::write(&stale_tmp, b"partial").map_err(|e| e.to_string())?;
    std::fs::write(dir.join("corrupt.json"), b"{bad").map_err(|e| e.to_string())?;

    let now = crate::util::now_ms();
    let big_log = "中文日志行\n".repeat(12_000);
    assert!(big_log.len() > MAX_PERSISTED_LOG_BYTES);
    let tasks = (0..(MAX_FINISHED_PER_SESSION + 5))
        .map(|i| PersistedTask {
            dispatch_id: None,
            id: format!("bg-fin-{i}"),
            name: format!("历史-{i}"),
            kind: BgTaskKind::Command,
            command: "echo ok".into(),
            status: BgTaskStatus::Completed,
            pid: None,
            pid_start: None,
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
            wake_pending: None,
            resume: None,
        })
        .collect();
    write_snapshot(data.path(), "s1", tasks);

    let h = RecoveryHarness::open(data.path());
    h.mgr.restore(&["s1".into(), "corrupt".into()]).await;
    assert!(!stale_tmp.exists());
    assert!(h.mgr.list("corrupt").await.is_empty());
    assert_eq!(h.mgr.list("s1").await.len(), MAX_FINISHED_PER_SESSION);
    let latest_id = format!("bg-fin-{}", MAX_FINISHED_PER_SESSION + 4);
    let (tail, truncated) = h
        .mgr
        .read_log("s1", &latest_id, 65_536)
        .await
        .map_err(|e| e.to_string())?;
    assert!(truncated && tail.contains("中文日志行"));

    h.mgr.stop_for_session("s1").await;
    assert!(!snapshot_file(data.path(), "s1").exists());
    Ok(())
}
