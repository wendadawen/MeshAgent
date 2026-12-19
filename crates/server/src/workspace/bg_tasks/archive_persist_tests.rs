use std::sync::mpsc as std_mpsc;

use futures_util::poll;
use tokio::sync::oneshot;

use super::*;

#[tokio::test(start_paused = true)]
async fn stop_for_session_cleans_concurrent_persist_and_allows_subsequent_create()
-> Result<(), String> {
    let mut h = Harness::new();

    // 占住 tasks 锁让并发新建先拿到 io_lock 进入持久化，再让归档排队竞争，确定性复现交错。
    let tasks_guard = h.mgr.tasks.lock().await;
    let mut create_fut = Box::pin(h.mgr.schedule_timer_duration(
        "s1",
        Some("并发新建".into()),
        Duration::from_millis(50),
        "归档前进入持久化的任务不应唤醒".into(),
    ));
    assert!(poll!(create_fut.as_mut()).is_pending());
    assert!(
        h.mgr.io_locks.get_or_create("s1").try_lock().is_err(),
        "并发新建应已持有会话持久化锁"
    );

    let mut archive_fut = Box::pin(h.mgr.stop_for_session("s1"));
    assert!(poll!(archive_fut.as_mut()).is_pending());
    drop(tasks_guard);

    let (created, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(create_fut, archive_fut)
    })
    .await
    .map_err(|_| "并发新建与归档超时".to_owned())?;
    let created = created.map_err(|e| e.to_string())?;

    assert!(
        h.mgr.list("s1").await.is_empty(),
        "归档返回后不得残留并发新建任务"
    );
    assert!(
        !h.snapshot_path("s1").exists(),
        "归档返回后不得残留会话快照文件"
    );
    assert!(matches!(
        h.mgr.stop("s1", &created.id).await,
        Err(WorkspaceError::NotFound(_))
    ));
    tokio::time::advance(Duration::from_millis(120)).await;
    tokio::task::yield_now().await;
    assert!(
        h.wake_rx.try_recv().is_err(),
        "已清理的并发新建定时器不得触发唤醒"
    );

    // 归档状态下晚到新建必须被 closed_sessions 拒绝；取消归档 reopen_session 后恢复正常新建与唤醒。
    assert!(
        h.schedule_timer("s1", "晚到新建", Duration::from_millis(40), "应被拒绝")
            .await
            .is_err()
    );
    h.mgr.reopen_session("s1");
    let (next, next_ref, _) = h
        .schedule_timer("s1", "后续新建", Duration::from_millis(40), "正常后续唤醒")
        .await?;
    assert_eq!(h.mgr.list("s1").await.len(), 1);
    assert!(h.snapshot_path("s1").is_file());
    tokio::time::advance(Duration::from_millis(40)).await;
    let notice = h.recv_wake().await?;
    wait_task_exit(&next_ref).await?;
    assert!(notice.message.contains(&next.id) && notice.message.contains("正常后续唤醒"));
    tokio::time::advance(Duration::from_millis(120)).await;
    assert!(h.wake_rx.try_recv().is_err(), "后续新建定时器只能唤醒一次");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_for_session_cleans_persist_during_wake_drain_and_serializes_archives()
-> Result<(), String> {
    let data_dir = TestDir::new("wake-drain-persist");
    let (tx, _rx) = broadcast::channel(16);
    let mgr = BackgroundTaskManager::new(tx, data_dir.path().to_path_buf());
    let (entered_tx, entered_rx) = oneshot::channel();
    let entered_tx = StdMutex::new(Some(entered_tx));
    let (release_tx, release_rx) = std_mpsc::channel();
    let release_rx = StdMutex::new(release_rx);
    let order = Arc::new(StdMutex::new(Vec::new()));
    let order_cb = Arc::clone(&order);

    mgr.set_wake_callback(Arc::new(move |_| {
        if let Some(tx) = entered_tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(());
        }
        let _ = release_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recv_timeout(Duration::from_secs(2));
        order_cb
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push("wake_done");
        Box::pin(std::future::ready(Ok(())))
    }));

    let first = mgr
        .schedule_timer_duration("s1", Some("在途".into()), Duration::ZERO, "触发".into())
        .await
        .map_err(|e| e.to_string())?;
    let first_task = mgr
        .find_task("s1", &first.id)
        .await
        .map_err(|e| e.to_string())?;
    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .map_err(|_| "等待进入唤醒回调超时".to_owned())?
        .map_err(|_| "进入唤醒通道关闭".to_owned())?;

    let mut archive_a = Box::pin(mgr.stop_for_session("s1"));
    assert!(poll!(archive_a.as_mut()).is_pending());
    let mut archive_b = Box::pin(mgr.stop_for_session("s1"));
    assert!(
        poll!(archive_b.as_mut()).is_pending(),
        "并发二次归档也须等待在途唤醒结束"
    );
    assert!(
        mgr.io_locks.get_or_create("s1").try_lock().is_ok(),
        "等待唤醒闸门期间不得持有 io_lock"
    );

    // 归档已置位 closed_sessions，等待唤醒闸门期间晚到的新建必须直接拒绝，绝不重新落盘。
    let mid = tokio::time::timeout(
        Duration::from_secs(2),
        mgr.schedule_timer_duration(
            "s1",
            Some("闸门期新建".into()),
            Duration::from_secs(60),
            "不应残留".into(),
        ),
    )
    .await
    .map_err(|_| "闸门期并发新建超时".to_owned())?;
    assert!(mid.is_err(), "归档中会话必须拒绝晚到新建");

    let _ = release_tx.send(());
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(archive_a, archive_b);
    })
    .await
    .map_err(|_| "等待双归档完成超时".to_owned())?;
    order
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push("archive_done");
    wait_task_exit(&first_task).await?;

    let recorded = order.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(recorded, vec!["wake_done", "archive_done"]);
    assert!(mgr.list("s1").await.is_empty());
    assert!(!data_dir.path().join("runtime/bg-tasks/s1.json").exists());
    // 所有活跃任务与归档退出后，弱引用会话锁表自动回收，不保留永久墓碑。
    assert!(mgr.wake_gates.get_existing("s1").is_none());
    assert!(mgr.io_locks.get_existing("s1").is_none());
    Ok(())
}
