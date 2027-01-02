use super::recovery_tests::{RecoveryHarness, snapshot_file, write_snapshot};
use super::store::{MAX_PERSISTED_LOG_BYTES, MAX_SNAPSHOT_BYTES};
use super::task::TaskEnd;
use super::tests::TestDir;
use super::*;
use tokio::sync::mpsc;
use tokio::time::timeout;

fn snapshot(dir: &TestDir) -> SessionSnapshot {
    let bytes = std::fs::read(snapshot_file(dir.path(), "s1")).unwrap();
    assert!(bytes.len() <= MAX_SNAPSHOT_BYTES);
    serde_json::from_slice(&bytes).unwrap()
}

async fn shutdown(mgr: &BackgroundTaskManager) {
    timeout(Duration::from_secs(3), mgr.shutdown())
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn shutdown_then_sibling_commit_preserves_timer_across_first_new_submission() {
    let data = TestDir::new("shutdown-late-commit");
    let h = RecoveryHarness::open(data.path());
    let timer = h
        .mgr
        .schedule_timer("s1", None, 3600, "重启后执行".into())
        .await
        .unwrap();
    let timer_task = h.mgr.find_task("s1", &timer.id).await.unwrap();
    // 不启动真实命令，精确控制命令的终态提交发生在定时器驱动退出之后。
    let (cmd, _rx) = ManagedTask::new(BgTaskKind::Command, None, "命令".into(), None, None, None);
    let gate = Arc::new(Mutex::new(()));
    h.mgr
        .persist_and_insert_with_slot("s1", cmd.clone(), None, delivery::PendingDriver::Noop)
        .await
        .unwrap();
    h.mgr.begin_shutdown();
    timeout(Duration::from_secs(2), timer_task.cancel.closed())
        .await
        .unwrap();
    assert_eq!(timer_task.snapshot().status, BgTaskStatus::Stopped);
    h.mgr
        .finish_and_notify(
            TaskCtx {
                session_id: "s1",
                task: &cmd,
                wake_gate: &gate,
            },
            TaskEnd {
                status: BgTaskStatus::Completed,
                exit_code: Some(0),
                persist: true,
                wake: false,
                log_note: None,
            },
        )
        .await;
    shutdown(&h.mgr).await;
    let old = snapshot(&data);
    assert!(
        old.tasks.iter().any(|t| t.id == timer.id
            && t.status == BgTaskStatus::Running
            && t.finished_at.is_none())
    );
    let next = RecoveryHarness::open(data.path());
    next.mgr.restore(&["s1".into()]).await;
    let added = next
        .mgr
        .schedule_timer("s1", None, 3600, "新任务".into())
        .await
        .unwrap();
    let current = snapshot(&data);
    for id in [timer.id, added.id] {
        assert!(
            current
                .tasks
                .iter()
                .any(|t| t.id == id && t.status == BgTaskStatus::Running)
        );
    }
    shutdown(&next.mgr).await;
}

#[tokio::test(start_paused = true)]
async fn failed_wake_is_durable_and_only_acknowledgement_clears_it() {
    let data = TestDir::new("outbox");
    let h = RecoveryHarness::open(data.path());
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.mgr.set_wake_callback(Arc::new(move |notice| {
        tx.send(notice.message).unwrap();
        Box::pin(async { Err("会话暂不可用".into()) })
    }));
    h.mgr
        .schedule_timer_duration("s1", None, Duration::ZERO, "检查发布".into())
        .await
        .unwrap();
    let message = timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    shutdown(&h.mgr).await;
    let saved = &snapshot(&data).tasks[0];
    assert_eq!(saved.status, BgTaskStatus::Completed);
    assert_eq!(saved.wake_pending.as_ref(), Some(&message));
    let mut next = RecoveryHarness::open(data.path());
    next.mgr.restore(&["s1".into()]).await;
    assert_eq!(next.recv_wake().await.unwrap().message, message);
    shutdown(&next.mgr).await;
    assert!(snapshot(&data).tasks[0].wake_pending.is_none());
    let mut last = RecoveryHarness::open(data.path());
    last.mgr.restore(&["s1".into()]).await;
    assert!(last.wake_rx.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn busy_backlog_is_sent_once_without_results_already_read() {
    let data = TestDir::new("backlog");
    let h = RecoveryHarness::open(data.path());
    let busy = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let flag = Arc::clone(&busy);
    h.mgr.set_wake_callback(Arc::new(move |notice| {
        let refused = flag.load(std::sync::atomic::Ordering::SeqCst);
        tx.send((refused, notice.message)).unwrap();
        Box::pin(async move {
            if refused {
                Err("会话忙".into())
            } else {
                Ok(())
            }
        })
    }));
    let gate = h.mgr.wake_gates.get_or_create("s1");
    let mut ids = Vec::new();
    for name in ["编译", "单测", "打包"] {
        let (cmd, _rx) = ManagedTask::new(
            BgTaskKind::Command,
            Some(name.into()),
            name.into(),
            None,
            None,
            None,
        );
        h.mgr
            .persist_and_insert_with_slot("s1", cmd.clone(), None, delivery::PendingDriver::Noop)
            .await
            .unwrap();
        let end = TaskEnd {
            status: BgTaskStatus::Completed,
            exit_code: Some(0),
            persist: true,
            wake: true,
            log_note: None,
        };
        let ctx = TaskCtx {
            session_id: "s1",
            task: &cmd,
            wake_gate: &gate,
        };
        h.mgr.finish_and_notify(ctx, end).await;
        ids.push(cmd.id.clone());
    }
    let (info, _, _) = h.mgr.read_log_as_agent("s1", &ids[0], 100).await.unwrap();
    assert_eq!(info.status, BgTaskStatus::Completed);
    busy.store(false, std::sync::atomic::Ordering::SeqCst);
    let message = timeout(Duration::from_secs(120), async {
        loop {
            let (refused, message) = rx.recv().await.unwrap();
            if !refused {
                return message;
            }
        }
    })
    .await
    .unwrap();
    assert!(message.contains("单测") && message.contains("打包"));
    assert!(!message.contains("编译"), "已读过的结果不再提醒");
    // 越过全部退避时限，确认没有第二条。
    tokio::time::advance(Duration::from_secs(200)).await;
    shutdown(&h.mgr).await;
    while let Ok((refused, _)) = rx.try_recv() {
        assert!(refused, "合并送达后不应再次提醒");
    }
    assert!(
        snapshot(&data)
            .tasks
            .iter()
            .all(|t| t.wake_pending.is_none())
    );
}

#[tokio::test(start_paused = true)]
async fn transient_failure_retries_without_restart_and_shutdown_drains_ack_write() {
    let data = TestDir::new("retry");
    let h = RecoveryHarness::open(data.path());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let attempt = std::sync::atomic::AtomicUsize::new(0);
    h.mgr.set_wake_callback(Arc::new(move |notice| {
        let first = attempt.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0;
        tx.send(notice.message).unwrap();
        Box::pin(async move {
            if first {
                Err("稍后再试".into())
            } else {
                Ok(())
            }
        })
    }));
    h.mgr
        .schedule_timer_duration("s1", None, Duration::ZERO, "重试".into())
        .await
        .unwrap();
    let first = timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(snapshot(&data).tasks[0].wake_pending.is_some());
    let lock = h.mgr.io_locks.get_or_create("s1");
    let held = lock.lock().await;
    let retry = timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first, retry);
    let mut drain = std::pin::pin!(h.mgr.shutdown());
    assert!(
        futures_util::poll!(&mut drain).is_pending(),
        "停机不能越过在途确认落盘"
    );
    drop(held);
    timeout(Duration::from_secs(3), drain).await.unwrap();
    assert!(snapshot(&data).tasks[0].wake_pending.is_none());
}

#[tokio::test]
async fn escaped_logs_shrink_to_fit_without_blocking_cancel() {
    let data = TestDir::new("escaped");
    let h = RecoveryHarness::open(data.path());
    let mut running = Vec::new();
    for _ in 0..12 {
        let (task, rx) =
            ManagedTask::new(BgTaskKind::Command, None, "输出".into(), None, None, None);
        h.mgr
            .persist_and_insert_with_slot("s1", task.clone(), None, delivery::PendingDriver::Noop)
            .await
            .unwrap();
        running.push((task, rx));
    }
    for (task, _) in &running {
        let mut state = task.state.lock().unwrap();
        state.log.append(&vec![0; MAX_PERSISTED_LOG_BYTES]);
        state.log.append("末尾".as_bytes());
    }
    let (task, rx) = &running[0];
    let info = h.mgr.stop("s1", &task.id).await.unwrap();
    assert_eq!(info.status, BgTaskStatus::Stopped);
    assert!(*rx.borrow());
    let snap = snapshot(&data);
    assert_eq!(snap.tasks.len(), running.len());
    assert!(snap.tasks.iter().any(|r| r.log_truncated));
    assert!(snap.tasks.iter().all(|r| r.log.ends_with("末尾")));
}

#[tokio::test(start_paused = true)]
async fn log_pump_timeout_aborts_inherited_pipe_but_preserves_drained_tail() {
    use tokio::io::AsyncWriteExt;
    let (task, _rx) = ManagedTask::new(BgTaskKind::Command, None, "命令".into(), None, None, None);
    let (held, reader) = tokio::io::duplex(8);
    let (mut writer, finished) = tokio::io::duplex(16);
    writer.write_all(b"tail").await.unwrap();
    drop(writer);
    let pumps = [
        Some(spawn_log_pump(finished, task.clone())),
        Some(spawn_log_pump(reader, task.clone())),
    ];
    assert!(!task::drain_log_pumps(pumps).await);
    assert_eq!(task.tail_log(256), "tail");
    assert_eq!(
        Arc::strong_count(&task),
        1,
        "超时泵不得脱离管理继续占用日志"
    );
    drop(held);
}

#[tokio::test]
async fn oversized_prompt_and_command_never_reach_the_snapshot() {
    let data = TestDir::new("large-input");
    let h = RecoveryHarness::open(data.path());
    let text = "界".repeat(64 * 1024 / 3 + 1);
    assert!(matches!(
        h.mgr
            .spawn_command("s1", data.path().to_path_buf(), None, text.clone(), false)
            .await,
        Err(WorkspaceError::InvalidPath(_))
    ));
    assert!(matches!(
        h.mgr
            .schedule_timer_duration("s1", None, Duration::ZERO, text)
            .await,
        Err(WorkspaceError::InvalidPath(_))
    ));
    assert!(!snapshot_file(data.path(), "s1").exists());
    assert!(check_text_limit(&"a".repeat(64 * 1024)).is_ok());
}

#[tokio::test]
async fn stop_waits_for_driver_outside_snapshot_lock() {
    for archive in [false, true] {
        let data = TestDir::new("wait-for-driver");
        let h = RecoveryHarness::open(data.path());
        let (command, mut driver) = ManagedTask::new(
            BgTaskKind::Command,
            None,
            "测试".into(),
            Some(42),
            None,
            None,
        );
        h.mgr
            .persist_and_insert_with_slot(
                "s1",
                command.clone(),
                None,
                delivery::PendingDriver::Noop,
            )
            .await
            .unwrap();
        let stopping = async {
            if archive {
                h.mgr.stop_for_session("s1").await;
            } else {
                h.mgr.stop("s1", &command.id).await.unwrap();
            }
        };
        tokio::pin!(stopping);
        timeout(Duration::from_secs(2), async {
            tokio::select! {
                biased;
                _ = &mut stopping => panic!("驱动还未退出"),
                _ = wait_cancelled(&mut driver) => {}
            }
            let lock = h.mgr.io_locks.get_or_create("s1");
            let _io = tokio::select! {
                biased;
                _ = &mut stopping => panic!("驱动还未退出"),
                guard = lock.lock() => guard,
            };
            assert!(futures_util::poll!(&mut stopping).is_pending());
            drop(driver);
            stopping.await;
        })
        .await
        .expect("等待驱动时不能占用快照锁");
    }
}

#[tokio::test]
async fn restore_delivers_overdue_in_background_and_skips_closed_or_stopping() -> Result<(), String>
{
    let data = TestDir::new("restore-async-closed");
    let now = crate::util::now_ms();
    let overdue_rec = |id: &str| PersistedTask {
        dispatch_id: None,
        id: id.into(),
        name: id.into(),
        kind: BgTaskKind::Timer,
        command: "延迟检查".into(),
        status: BgTaskStatus::Running,
        pid: None,
        pid_start: None,
        exit_code: None,
        started_at: now - 60_000,
        finished_at: None,
        fire_at: Some(now - 10_000),
        log: String::new(),
        log_truncated: false,
        wake_pending: None,
        resume: None,
    };
    write_snapshot(data.path(), "s-slow", vec![overdue_rec("tmr-slow")]);
    write_snapshot(data.path(), "s-closed", vec![overdue_rec("tmr-closed")]);

    let h = RecoveryHarness::open(data.path());
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let gate_rx = Arc::new(tokio::sync::Mutex::new(Some(gate_rx)));
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<String>();
    let done_tx = Arc::new(StdMutex::new(Some(done_tx)));
    h.mgr.set_wake_callback(Arc::new(move |n| {
        let gate_rx = Arc::clone(&gate_rx);
        let done_tx = Arc::clone(&done_tx);
        Box::pin(async move {
            let rx = gate_rx.lock().await.take();
            if let Some(rx) = rx {
                let _ = rx.await;
            }
            if let Some(tx) = crate::util::lock_unpoisoned(&done_tx).take() {
                let _ = tx.send(n.session_id);
            }
            Ok(())
        })
    }));

    // 预先封禁 s-closed，验证 restore_session 在 io_lock 内跳过已关闭会话。
    h.mgr.stop_for_session("s-closed").await;
    write_snapshot(data.path(), "s-closed", vec![overdue_rec("tmr-closed")]);

    // 即使唤醒回调阻塞在 gate_rx 上，restore 也必须立即返回，不阻塞 Hub 启动。
    timeout(
        Duration::from_secs(2),
        h.mgr.restore(&["s-slow".into(), "s-closed".into()]),
    )
    .await
    .map_err(|_| "restore 不应被慢速逾期唤醒回调阻塞".to_owned())?;
    assert!(h.mgr.list("s-closed").await.is_empty());
    assert_eq!(h.mgr.list("s-slow").await.len(), 1);

    let _ = gate_tx.send(());
    let woken = timeout(Duration::from_secs(2), done_rx)
        .await
        .map_err(|_| "等待后台逾期唤醒完成超时".to_owned())?
        .map_err(|_| "后台唤醒通知通道关闭".to_owned())?;
    assert_eq!(woken, "s-slow");
    shutdown(&h.mgr).await;
    Ok(())
}

#[tokio::test]
async fn spawn_slot_reservation_blocks_over_limit_before_shell_and_releases_on_drop()
-> Result<(), String> {
    let data = TestDir::new("spawn-reserve");
    let h = RecoveryHarness::open(data.path());
    let mut slots = Vec::new();
    for _ in 0..super::task::MAX_RUNNING_PER_SESSION {
        slots.push(
            h.mgr
                .reserve_spawn_slot("s1", true)
                .await
                .map_err(|e| e.to_string())?,
        );
    }
    assert!(h.mgr.reserve_spawn_slot("s1", true).await.is_err());
    assert!(!h.mgr.stop_if_idle(|| panic!("在途启动不得停机")));
    assert!(
        h.mgr
            .spawn_command(
                "s1",
                data.path().to_path_buf(),
                None,
                "echo no".into(),
                false
            )
            .await
            .is_err()
    );
    let _ = slots.pop();
    let extra = h
        .mgr
        .reserve_spawn_slot("s1", true)
        .await
        .map_err(|e| e.to_string())?;
    extra.release();
    drop(slots);
    assert_eq!(h.mgr.reserved_spawns.count("s1"), 0);
    assert!(!h.mgr.stop_if_idle(|| false));
    h.mgr
        .reserve_spawn_slot("s1", false)
        .await
        .map_err(|err| err.to_string())?
        .release();
    assert!(h.mgr.stop_if_idle(|| true));
    assert!(h.mgr.reserve_spawn_slot("s1", false).await.is_err());
    Ok(())
}

#[tokio::test]
async fn finalize_insert_and_send_failure_rollback_task_awake_guard_slot_and_snapshot()
-> Result<(), String> {
    let dir = TestDir::new("bg-rollback-send");
    let store = SnapshotStore::new(dir.path());
    let tasks_map: Arc<Mutex<HashMap<String, SessionTasks>>> = Arc::default();
    let reservations = SpawnReservations::default();
    let snap_path = dir.path().join("runtime/bg-tasks/s1.json");

    // 1) tx.is_closed() 快速取消分支。
    let slot_a = reservations.reserve("s1", true);
    let (task_a, _rx_a) = ManagedTask::new(
        BgTaskKind::Timer,
        Some("ghost-a".into()),
        "never run".into(),
        None,
        None,
        Some(Duration::from_secs(60)),
    );
    let snap_a = SessionSnapshot {
        version: SNAPSHOT_VERSION,
        session_id: "s1".into(),
        tasks: vec![task_a.to_persisted()],
    };
    store
        .write_or_remove("s1".into(), Some(snap_a))
        .await
        .map_err(|e| e.to_string())?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    drop(rx);
    delivery::finalize_insert_or_rollback(
        delivery::PendingInsert {
            store: &store,
            tasks_map: &tasks_map,
            sid: "s1".into(),
            task: Arc::clone(&task_a),
            new_wake_gate: Arc::new(Mutex::new(())),
            slot: Some(slot_a),
            rollback_snap: None,
            driver: delivery::PendingDriver::Noop,
            io_guard: Arc::new(Mutex::new(())).lock_owned().await,
        },
        tx,
    )
    .await;
    assert!(tasks_map.lock().await.is_empty());
    assert_eq!(reservations.count("s1"), 0);
    assert!(!snap_path.exists());

    // 2) 已 arm KeepAwake 且已入表后 tx.send 失败分支。
    let slot_b = reservations.reserve("s1", true);
    let (task_b, _rx_b) = ManagedTask::new(
        BgTaskKind::Timer,
        Some("ghost-b".into()),
        "never run".into(),
        None,
        None,
        Some(Duration::from_secs(60)),
    );
    let snap_b = SessionSnapshot {
        version: SNAPSHOT_VERSION,
        session_id: "s1".into(),
        tasks: vec![task_b.to_persisted()],
    };
    store
        .write_or_remove("s1".into(), Some(snap_b))
        .await
        .map_err(|e| e.to_string())?;
    task_b.arm_keep_awake();
    assert!(task::task_holds_awake_guard(&task_b));
    let mut guard = tasks_map.lock().await;
    let bucket = guard
        .entry("s1".into())
        .or_insert_with(|| SessionTasks::new(Arc::new(Mutex::new(()))));
    bucket.items.push(Arc::clone(&task_b));
    let inserted_id = task_b.id.clone();

    delivery::rollback_inserted_locked(
        guard,
        "s1",
        &inserted_id,
        Arc::clone(&task_b),
        Some(slot_b),
        &store,
        None,
    )
    .await;

    assert!(tasks_map.lock().await.is_empty(), "内存不得残留幽灵任务");
    assert_eq!(reservations.count("s1"), 0, "在途运行槽位必须释放");
    assert!(
        !task::task_holds_awake_guard(&task_b),
        "KeepAwake 租约必须释放"
    );
    assert_eq!(task_b.snapshot().status, BgTaskStatus::Stopped);
    assert!(!snap_path.exists(), "落盘快照必须回滚清理");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn busy_timer_can_be_withdrawn_before_restart() {
    let data = TestDir::new("withdraw");
    let h = RecoveryHarness::open(data.path());
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.mgr.set_wake_callback(Arc::new(move |_| {
        tx.send(()).unwrap();
        Box::pin(async { Err("Busy".into()) })
    }));
    let timer = h
        .mgr
        .schedule_timer_duration("s1", None, Duration::ZERO, "撤回".into())
        .await
        .unwrap();
    timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(h.mgr.list("s1").await[0].status, BgTaskStatus::Pending);
    assert_eq!(
        h.mgr.stop("s1", &timer.id).await.unwrap().status,
        BgTaskStatus::Stopped
    );
    shutdown(&h.mgr).await;
    assert!(snapshot(&data).tasks[0].wake_pending.is_none());
    let next = RecoveryHarness::open(data.path());
    next.mgr.restore(&["s1".into()]).await;
    assert_eq!(next.mgr.list("s1").await[0].status, BgTaskStatus::Stopped);
}

#[tokio::test]
async fn wake_slots_reserved_before_acceptance_never_evict_promises() {
    let data = TestDir::new("reserve");
    let h = RecoveryHarness::open(data.path());
    let mut bucket = SessionTasks::new(h.mgr.wake_gates.get_or_create("s1"));
    for i in 1..task::MAX_PENDING_WAKE_PER_SESSION {
        let (timer, _) = ManagedTask::new(BgTaskKind::Timer, None, i.to_string(), None, None, None);
        timer.finish_with_note(
            BgTaskStatus::Completed,
            None,
            i as i64,
            None,
            Some(i.to_string()),
        );
        bucket.items.push(timer);
    }
    h.mgr.tasks.lock().await.insert("s1".into(), bucket);
    let slot = h.mgr.reserve_spawn_slot("s1", true).await.unwrap();
    assert!(
        h.mgr
            .schedule_timer("s1", None, 600, "超出".into())
            .await
            .is_err()
    );
    assert!(h.mgr.reserve_spawn_slot("s1", false).await.is_ok());
    drop(slot);
    h.mgr
        .schedule_timer("s1", None, 600, "最后".into())
        .await
        .unwrap();
    assert!(
        h.mgr
            .schedule_timer("s1", None, 600, "超出".into())
            .await
            .is_err()
    );
    assert_eq!(
        snapshot(&data).tasks.len(),
        task::MAX_PENDING_WAKE_PER_SESSION
    );
    shutdown(&h.mgr).await;
}

#[tokio::test]
async fn shutdown_persists_drained_command_output() {
    let data = TestDir::new("shutdown-log");
    let h = RecoveryHarness::open(data.path());
    let (task, _) = ManagedTask::new(
        BgTaskKind::Command,
        None,
        "命令".into(),
        Some(4242),
        Some("boot-1".into()),
        None,
    );
    h.mgr
        .persist_and_insert_with_slot("s1", task.clone(), None, delivery::PendingDriver::Noop)
        .await
        .unwrap();
    h.mgr
        .append_log_for_test("s1", &task.id, "最终输出")
        .await
        .unwrap();
    let gate = h.mgr.wake_gates.get_or_create("s1");
    h.mgr.begin_shutdown();
    h.mgr
        .finish_and_notify(
            TaskCtx {
                session_id: "s1",
                task: &task,
                wake_gate: &gate,
            },
            TaskEnd::from_command(CommandOutcome::Shutdown, true),
        )
        .await;
    shutdown(&h.mgr).await;
    let saved = &snapshot(&data).tasks[0];
    assert!(saved.log.contains("最终输出"));
    assert!(saved.log.contains("Hub 重启中断"));
    assert_eq!(saved.status, BgTaskStatus::Stopped);
    assert_eq!(saved.pid, None);
    assert_eq!(saved.pid_start, None);
    assert_eq!(task.snapshot().pid, None);
    assert!(saved.wake_pending.is_some());
    assert!(
        TaskEnd::from_command(CommandOutcome::Cancelled, false)
            .log_note
            .is_none(),
        "手动取消命令不应写入重启中断说明"
    );
}
