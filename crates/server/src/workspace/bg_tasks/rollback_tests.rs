//! 后台任务入表取消窗口回滚回归测试（验证零幽灵 Running、零 KeepAwake 租约与槽位泄漏）。

use super::*;
use crate::workspace::test_support::TestDir;

#[tokio::test]
async fn finalize_insert_and_send_failure_rollback_task_awake_guard_slot_and_snapshot()
-> Result<(), String> {
    let dir = TestDir::new("bg-rollback-send");
    let store = SnapshotStore::new(dir.path());
    let tasks_map: Arc<Mutex<HashMap<String, SessionTasks>>> = Arc::default();
    let reservations = SpawnReservations::default();
    let snap_path = dir.path().join("runtime/bg-tasks/s1.json");

    // 1) tx.is_closed() 快速取消分支。
    let slot_a = reservations.reserve("s1");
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
        },
        tx,
    )
    .await;
    assert!(tasks_map.lock().await.is_empty());
    assert_eq!(reservations.count("s1"), 0);
    assert!(!snap_path.exists());

    // 2) 已 arm KeepAwake 且已入表后 tx.send 失败分支。
    let slot_b = reservations.reserve("s1");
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
