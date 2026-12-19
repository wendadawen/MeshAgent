//! 冷启动窗口与续跑失败回归：切模型不误杀刚发的消息、入库前失败不卡死队列与驱动回收、忙态入队先清暂停。

use tokio::sync::Notify;

use super::extra::mock_params;
use super::fake_driver::Gate;
use super::*;
use crate::sessions::queue_state::QueueGate;
use crate::storage::Store;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[tokio::test]
async fn model_switch_during_cold_launch_retries_instead_of_failing_the_message() -> TestResult {
    let root = std::env::temp_dir().join(format!("mesh-launch-{}", uuid::Uuid::new_v4()));
    let (data_dir, work_dir) = (root.join("data"), root.join("work"));
    tokio::fs::create_dir_all(&data_dir).await?;
    tokio::fs::create_dir_all(&work_dir).await?;
    let (entered, release): Gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (opens, log) = (LaunchLog::default(), Arc::new(Mutex::new(Vec::new())));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(FakeDriver {
        opens: Arc::clone(&opens),
        log: Arc::clone(&log),
        open_gate: Some((Arc::clone(&entered), Arc::clone(&release))),
        ..FakeDriver::new(ProviderKind::Mock)
    }));
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let m = SessionManager::new(store, Arc::new(registry), data_dir);
    let cwd = Some(work_dir.to_string_lossy().into_owned());
    let sid = m.create_session(mock_params(cwd, None, None)).await?.id;
    let mut rx = m.subscribe();

    m.send_message(&sid, "冷启动消息", Vec::new(), false)
        .await?;
    // 第一次拉起卡在 open：此时用户切换了模型，该次拉起作废，必须基于最新快照重试而不是让消息失败。
    entered.notified().await;
    m.live_for(&sid).await?.inner.lock().await.session.model = "fake-model-next".into();
    release.notify_one();
    entered.notified().await;
    release.notify_one();

    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert_eq!(opens.lock().await.len(), 2);
    assert_eq!(*log.lock().await, ["冷启动消息"]);
    assert_eq!(m.get_session(&sid).await?.status, SessionStatus::Idle);
    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn queue_launch_failure_holds_queue_marks_error_and_lets_driver_be_reaped() -> TestResult {
    let h = harness().await?;
    let m = &h.manager;
    let cwd = Some(h.dir.to_string_lossy().into_owned());
    let sid = m.create_session(mock_params(cwd, None, None)).await?.id;
    let mut rx = m.subscribe();
    m.send_message(&sid, "block", Vec::new(), false).await?;
    wait_event(&mut rx, |e| matches!(e, Event::ApprovalRequested { .. })).await?;
    m.send_message(&sid, "待续跑", Vec::new(), false).await?;
    assert!(m.send_system_message(&sid, "系统提醒".into()).await?);

    // 停机屏障已立：收尾续跑在入库前即被拒绝（尚未提交任何轮次），不能静默卡死。
    m.engine.shutting_down.store(true, Ordering::SeqCst);
    m.respond_approval(&sid, "ap-1", ApprovalDecision::Allow)
        .await?;
    wait_event(
        &mut rx,
        |e| matches!(e, Event::SessionUpdated { session } if session.status == SessionStatus::Error),
    )
    .await?;

    let live = m.live_for(&sid).await?;
    {
        let state = live.inner.lock().await;
        assert_eq!(state.gate, QueueGate::Held);
        assert_eq!(state.queue.len(), 1);
        assert_eq!(state.system_queue.len(), 1);
        // 搁置队列与 Error 态下的系统唤醒都不再占用驱动，空闲回收不会被永远挡住。
        assert!(state.can_detach_driver());
    }
    assert_eq!(m.reap_idle_drivers(Duration::ZERO).await, 1);
    assert_eq!(*h.log.lock().await, ["block"]);
    Ok(())
}

#[tokio::test]
async fn busy_send_clears_pause_before_queueing() -> TestResult {
    let h = harness().await?;
    let m = &h.manager;
    let cwd = Some(h.dir.to_string_lossy().into_owned());
    let sid = m.create_session(mock_params(cwd, None, None)).await?.id;
    let mut rx = m.subscribe();
    m.send_message(&sid, "block", Vec::new(), false).await?;
    wait_event(&mut rx, |e| matches!(e, Event::ApprovalRequested { .. })).await?;
    h.store.set_auto_continue_paused(&sid, true).await?;
    let (queued, id) = m.send_message(&sid, "忙态排队", Vec::new(), false).await?;
    assert!(queued && id.is_some());
    assert!(!h.store.is_auto_continue_paused(&sid).await?);
    Ok(())
}

#[tokio::test]
async fn cold_stop_bumps_driver_gen_and_cancels_inflight_open_without_retry() -> TestResult {
    let root = std::env::temp_dir().join(format!("mesh-cold-stop-{}", uuid::Uuid::new_v4()));
    let (data_dir, work_dir) = (root.join("data"), root.join("work"));
    tokio::fs::create_dir_all(&data_dir).await?;
    tokio::fs::create_dir_all(&work_dir).await?;
    let (entered, release): Gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (opens, log) = (LaunchLog::default(), Arc::new(Mutex::new(Vec::new())));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(FakeDriver {
        opens: Arc::clone(&opens),
        log: Arc::clone(&log),
        open_gate: Some((Arc::clone(&entered), Arc::clone(&release))),
        ..FakeDriver::new(ProviderKind::Mock)
    }));
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let m = SessionManager::new(store, Arc::new(registry), data_dir);
    let cwd = Some(work_dir.to_string_lossy().into_owned());
    let sid = m.create_session(mock_params(cwd, None, None)).await?.id;
    let mut rx = m.subscribe();

    m.send_message(&sid, "冷启动待打断", Vec::new(), false)
        .await?;
    entered.notified().await;
    let gen_before = m.live_for(&sid).await?.inner.lock().await.driver_gen;

    m.interrupt_session(&sid).await?;
    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::TurnFinished {
                interrupted: true,
                ..
            }
        )
    })
    .await?;
    assert!(m.live_for(&sid).await?.inner.lock().await.driver_gen > gen_before);

    // 放行在途 open：不得重试拉起第二次，也不得安装驱动或投递被取消的消息。
    release.notify_one();
    let live = m.live_for(&sid).await?;
    let _init = live.driver_init.lock().await;
    assert_eq!(opens.lock().await.len(), 1);
    assert!(live.inner.lock().await.driver.is_none());
    assert!(log.lock().await.is_empty());

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn launch_obsolete_retries_on_mcp_dirty_cwd_external_id_and_fails_fast_on_shutdown()
-> TestResult {
    let root = std::env::temp_dir().join(format!("mesh-obsolete-{}", uuid::Uuid::new_v4()));
    let (data_dir, work_dir, work_dir2) = (root.join("data"), root.join("w1"), root.join("w2"));
    tokio::fs::create_dir_all(&data_dir).await?;
    tokio::fs::create_dir_all(&work_dir).await?;
    tokio::fs::create_dir_all(&work_dir2).await?;
    let (entered, release): Gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (opens, log) = (LaunchLog::default(), Arc::new(Mutex::new(Vec::new())));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(FakeDriver {
        opens: Arc::clone(&opens),
        log: Arc::clone(&log),
        open_gate: Some((Arc::clone(&entered), Arc::clone(&release))),
        ..FakeDriver::new(ProviderKind::Mock)
    }));
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let m = SessionManager::new(store, Arc::new(registry), data_dir);
    let sid = m
        .create_session(mock_params(
            Some(work_dir.to_string_lossy().into_owned()),
            None,
            None,
        ))
        .await?
        .id;
    let mut rx = m.subscribe();

    m.send_message(&sid, "检测作废", Vec::new(), false).await?;
    // 第 1 次 open 期间改 mcp_dirty + cwd -> 必须作废重试。
    entered.notified().await;
    {
        let live = m.live_for(&sid).await?;
        let mut st = live.inner.lock().await;
        st.mcp_dirty = true;
        st.session.cwd = Some(work_dir2.to_string_lossy().into_owned());
    }
    release.notify_one();

    // 第 2 次 open 期间改 external_id -> 再次作废重试。
    entered.notified().await;
    m.live_for(&sid)
        .await?
        .inner
        .lock()
        .await
        .session
        .external_id = Some("ext-new".into());
    release.notify_one();

    // 第 3 次 open 期间置停机标志 -> 直接返回 Err 不再重试。
    entered.notified().await;
    m.engine.shutting_down.store(true, Ordering::SeqCst);
    release.notify_one();

    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::TurnFinished {
                ok: false,
                interrupted: false,
                ..
            }
        )
    })
    .await?;
    assert_eq!(opens.lock().await.len(), 3);
    assert!(m.driver_of(&sid).await.is_none());
    assert!(log.lock().await.is_empty());

    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}
