//! 冷启动窗口与续跑失败回归：切模型不误杀刚发的消息、入库前失败不卡死队列与驱动回收、忙态入队先清暂停。

use std::sync::atomic::AtomicBool;

use tokio::sync::Notify;

use super::extra::mock_params;
use super::*;
use crate::sessions::queue_state::QueueGate;
use crate::sessions::test_support::fake_driver::Gate;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn gated_open_hub(
    tag: &str,
) -> TestResult<(TestHub, Gate, LaunchLog, Arc<Mutex<Vec<String>>>)> {
    let gate: Gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (opens, log) = (LaunchLog::default(), Arc::new(Mutex::new(Vec::new())));
    let driver = Arc::new(FakeDriver::from_config(FakeDriverConfig {
        opens: Arc::clone(&opens),
        log: Arc::clone(&log),
        open_gate: Some((Arc::clone(&gate.0), Arc::clone(&gate.1))),
        ..FakeDriverConfig::new(ProviderKind::Mock)
    }));
    let hub = TestHub::with_drivers(tag, vec![driver]).await?;
    Ok((hub, gate, opens, log))
}

#[tokio::test]
async fn model_switch_during_cold_launch_retries_instead_of_failing_the_message() -> TestResult {
    let (hub, (entered, release), opens, log) = gated_open_hub("launch").await?;
    let m = &hub.manager;
    let sid = m
        .create_session(mock_params(hub.cwd(), None, None))
        .await?
        .id;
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
    Ok(())
}

#[tokio::test]
async fn queue_launch_failure_holds_queue_marks_error_and_lets_driver_be_reaped() -> TestResult {
    let h = harness().await?;
    let m = &h.manager;
    let cwd = h.cwd();
    let sid = m.create_session(mock_params(cwd, None, None)).await?.id;
    let mut rx = m.subscribe();
    m.send_message(&sid, "block", Vec::new(), false).await?;
    wait_event(&mut rx, |e| matches!(e, Event::ApprovalRequested { .. })).await?;
    m.send_message(&sid, "待续跑", Vec::new(), false).await?;
    assert!(matches!(
        m.send_system_message(&sid, "系统提醒".into()).await,
        Err(crate::sessions::SessionError::Busy)
    ));

    // 停机屏障已立：收尾续跑在入库前即被拒绝（尚未提交任何轮次），不能静默卡死。
    m.engine.shutting_down.store(true, Ordering::SeqCst);
    m.respond_approval(&sid, "ap-1", ApprovalDecision::Allow, None)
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

        // 搁置队列不再占用驱动。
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
    let cwd = h.cwd();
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
    let (hub, (entered, release), opens, log) = gated_open_hub("cold-stop").await?;
    let m = &hub.manager;
    let sid = m
        .create_session(mock_params(hub.cwd(), None, None))
        .await?
        .id;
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

    // 不放行旧 open，停止也必须释放初始化锁。
    let live = m.live_for(&sid).await?;
    let init = tokio::time::timeout(Duration::from_secs(1), live.driver_init.lock()).await?;
    drop(init);
    assert_eq!(opens.lock().await.len(), 1);
    assert!(live.inner.lock().await.driver.is_none());
    assert!(log.lock().await.is_empty());
    m.send_message(&sid, "新消息", vec![], false).await?;
    tokio::time::timeout(Duration::from_secs(2), entered.notified()).await?;
    release.notify_one();
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert_eq!(*log.lock().await, ["新消息"]);
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn launch_obsolete_retries_on_mcp_dirty_cwd_external_id_and_fails_fast_on_shutdown()
-> TestResult {
    let (hub, (entered, release), opens, log) = gated_open_hub("obsolete").await?;
    let work_dir2 = hub.root.join("w2");
    tokio::fs::create_dir_all(&work_dir2).await?;
    let m = &hub.manager;
    let sid = m
        .create_session(mock_params(hub.cwd(), None, None))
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

    Ok(())
}

#[tokio::test]
async fn stale_dirty_driver_exit_during_cold_launch_never_kills_new_turn() -> TestResult {
    let (hub, (entered, release), opens, log) = gated_open_hub("cold-stale").await?;
    let m = &hub.manager;
    let sid = m
        .create_session(mock_params(hub.cwd(), None, None))
        .await?
        .id;
    let mut rx = m.subscribe();

    m.send_message(&sid, "首轮热启", Vec::new(), false).await?;
    entered.notified().await;
    release.notify_one();
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    let live = m.live_for(&sid).await?;
    let gen_before = {
        let mut st = live.inner.lock().await;
        st.mcp_dirty = true;
        assert!(st.driver.is_some());
        st.driver_gen
    };

    // 标脏后发新消息进入冷启动：reserve_turn 提交时即原子摘除旧驱动并递增 driver_gen。
    m.send_message(&sid, "冷启动新消息", Vec::new(), false)
        .await?;
    entered.notified().await;
    let gen_cold = {
        let st = live.inner.lock().await;
        assert!(st.cold_launching());
        assert!(st.driver.is_none(), "冷启动占位提交时必须同步摘除旧脏驱动");
        assert!(!st.session.process_alive);
        assert!(st.driver_gen > gen_before);
        st.driver_gen
    };

    // 1) 旧代次事件泵退出：被 driver_gen 拦截，绝不误杀新冷启动轮次。
    let (tx1, rx1) = tokio::sync::mpsc::unbounded_channel();
    drop(tx1);
    crate::sessions::pump::run_pump(rx1, m.engine.clone(), Arc::clone(&live), gen_before, None)
        .await;
    // 2) 即使同代次发生关闭回调：on_driver_closed 的 !cold_launching() 兜底同样绝不误杀。
    let (tx2, rx2) = tokio::sync::mpsc::unbounded_channel();
    drop(tx2);
    crate::sessions::pump::run_pump(rx2, m.engine.clone(), Arc::clone(&live), gen_cold, None).await;
    assert_eq!(m.get_session(&sid).await?.status, SessionStatus::Running);

    release.notify_one();
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert_eq!(opens.lock().await.len(), 2);
    assert_eq!(*log.lock().await, ["首轮热启", "冷启动新消息"]);
    assert_eq!(m.get_session(&sid).await?.status, SessionStatus::Idle);
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn fail_committed_launch_detaches_stuck_alive_driver_on_process_error() -> TestResult {
    let fail_send = Arc::new(AtomicBool::new(false));
    let drv = Arc::new(FakeDriver::from_config(FakeDriverConfig {
        delegate_mock: true,
        fail_send: Arc::clone(&fail_send),
        ..FakeDriverConfig::new(ProviderKind::Mock)
    }));
    let hub = TestHub::with_drivers("stuck-drv", vec![drv]).await?;
    let m = &hub.manager;
    let sid = m
        .create_session(mock_params(hub.cwd(), None, None))
        .await?
        .id;
    let mut rx = m.subscribe();

    m.send_message(&sid, "ok-1", Vec::new(), false).await?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let alive_driver = m.driver_of(&sid).await.ok_or("缺少存活驱动")?;
    assert!(alive_driver.process_status().await.alive);

    // 模拟驱动进程仍存活但 send_turn 报 Process/Unavailable：必须立即分离卡死驱动，下轮可重建恢复。
    fail_send.store(true, Ordering::SeqCst);
    assert!(
        m.send_message(&sid, "stuck-send", Vec::new(), false)
            .await
            .is_err()
    );
    assert!(
        m.driver_of(&sid).await.is_none(),
        "Process/Unavailable 启动失败必须分离卡死驱动"
    );
    assert!(!m.get_session(&sid).await?.process_alive);

    fail_send.store(false, Ordering::SeqCst);
    m.send_message(&sid, "ok-2", Vec::new(), false).await?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert_eq!(m.get_session(&sid).await?.status, SessionStatus::Idle);
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn send_during_wake_does_not_wait_and_gets_reset_context() -> TestResult {
    let (hub, (entered, release), _, log) = gated_open_hub("wake").await?;
    let m = &hub.manager;
    let mut s = hub
        .create_session(ProviderKind::Mock, None, None, None)
        .await?;
    s.external_id = Some("missing-thread".into());
    hub.store
        .save_session_events(
            &s,
            vec![Event::UserMessage {
                text: "原始需求".into(),
                images: vec![],
                send_key: None,
            }],
        )
        .await?;
    let mut rx = m.subscribe();
    let wake = m.wake_session(&s.id);
    tokio::pin!(wake);
    tokio::select! {_=&mut wake=>return Err("预热提前结束".into()),wait=tokio::time::timeout(Duration::from_secs(2),entered.notified())=>wait?}
    tokio::time::timeout(
        Duration::from_secs(1),
        m.send_message(&s.id, "继续", vec![], false),
    )
    .await??;
    release.notify_one();
    wake.await?;
    wait_event(&mut rx, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert!(log.lock().await[0].contains("原始需求"));
    Ok(())
}

#[tokio::test]
async fn resident_reconnect_delivers_history_before_first_followup() -> TestResult {
    let (h, sid) = {
        let h = harness().await?;
        let sid = h
            .create_session(ProviderKind::Mock, None, None, None)
            .await?
            .id;
        (h, sid)
    };
    let mut rx = h.manager.subscribe();
    h.manager
        .send_message(&sid, "保留约束", vec![], false)
        .await?;
    wait_event(&mut rx, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let live = h.manager.live_for(&sid).await?;
    {
        let mut st = live.inner.lock().await;
        st.session.external_id = Some("missing-thread".into());
        st.session.process_alive = false;
    }
    h.manager.send_message(&sid, "继续", vec![], false).await?;
    wait_event(&mut rx, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert!(h.log.lock().await[1].contains("保留约束"));
    Ok(())
}
