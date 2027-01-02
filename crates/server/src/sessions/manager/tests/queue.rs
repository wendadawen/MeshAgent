//! 会话出队优先级与打断搁置回归：用户输入优先于系统续跑，打断后用户排队保持且独立提醒存活。

use mesh_protocol::TurnKind;
use tokio::sync::broadcast;

use super::extra::mock_params;
use super::*;
use crate::sessions::queue_state::QueueGate;
use crate::sessions::turn::{LaunchMode, TurnSpec, launch_turn_as};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn open_session(h: &Harness) -> TestResult<(String, broadcast::Receiver<EventEnvelope>)> {
    let rx = h.manager.subscribe();
    let s = h
        .manager
        .create_session(mock_params(h.cwd(), None, None))
        .await?;
    Ok((s.id, rx))
}

async fn start_blocked(
    m: &SessionManager,
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
    system: bool,
) -> TestResult {
    if system {
        m.send_system_message(sid, "block".into()).await?;
        events::wait_session_event(rx, sid, |e| matches!(e, Event::ApprovalRequested { .. }))
            .await?;
    } else {
        events::start_blocked(m, rx, sid, "block").await?;
    }
    Ok(())
}

async fn queue_user(m: &SessionManager, sid: &str, text: &str, steer: bool) -> TestResult<String> {
    let (queued, id) = m.send_message(sid, text, Vec::new(), steer).await?;
    assert!(queued);
    Ok(id.ok_or("缺少排队 ID")?)
}

async fn collect_turns(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    need_interrupt: bool,
    ok_turns: usize,
) -> TestResult<Vec<TurnKind>> {
    let (mut kinds, mut saw_interrupt, mut done) = (Vec::new(), !need_interrupt, 0);
    wait_event(rx, |event| {
        if let Event::TurnStarted { kind, .. } = event {
            kinds.push(*kind);
        }
        if matches!(
            event,
            Event::TurnFinished {
                ok: false,
                interrupted: true,
                ..
            }
        ) {
            saw_interrupt = true;
        }
        if saw_interrupt && matches!(event, Event::TurnFinished { ok: true, .. }) {
            done += 1;
        }
        saw_interrupt && done == ok_turns
    })
    .await?;
    Ok(kinds)
}

async fn assert_state(
    m: &SessionManager,
    sid: &str,
    status: Option<SessionStatus>,
    expected_queue: &[&str],
) -> TestResult {
    let detail = m.get_session_detail(sid, None).await?;
    if let Some(expected) = status {
        assert_eq!(detail.session.status, expected);
    }
    let texts: Vec<_> = detail.queue.iter().map(|q| q.text.as_str()).collect();
    assert_eq!(texts, expected_queue);
    Ok(())
}

#[tokio::test]
async fn user_queue_drains_while_system_wakes_return_busy() -> TestResult {
    let h = harness().await?;
    let (m, (sid, mut rx)) = (&h.manager, open_session(&h).await?);

    start_blocked(m, &mut rx, &sid, false).await?;
    queue_user(m, &sid, "user-1", false).await?;
    assert!(matches!(
        m.send_system_message(&sid, "sys-1".into()).await,
        Err(crate::sessions::SessionError::Busy)
    ));
    queue_user(m, &sid, "user-2", false).await?;
    m.respond_approval(&sid, "ap-1", ApprovalDecision::Allow, None)
        .await?;
    assert_eq!(
        collect_turns(&mut rx, false, 3).await?,
        [TurnKind::Chat, TurnKind::Chat]
    );
    assert_eq!(*h.log.lock().await, ["block", "user-1", "user-2"]);
    start_blocked(m, &mut rx, &sid, true).await?;
    assert!(matches!(
        m.send_system_message(&sid, "sys-after".into()).await,
        Err(crate::sessions::SessionError::Busy)
    ));
    queue_user(m, &sid, "user-urgent", true).await?;
    m.respond_approval(&sid, "ap-1", ApprovalDecision::Allow, None)
        .await?;
    assert_eq!(collect_turns(&mut rx, false, 2).await?, [TurnKind::Chat]);
    assert_eq!(
        *h.log.lock().await,
        ["block", "user-1", "user-2", "block", "user-urgent"]
    );
    Ok(())
}

#[tokio::test]
async fn interrupt_holds_queue_until_resume_then_accepts_system_wake() -> TestResult {
    let h = harness().await?;
    let (m, (sid, mut rx)) = (&h.manager, open_session(&h).await?);

    start_blocked(m, &mut rx, &sid, false).await?;
    let held_id = queue_user(m, &sid, "user-held", false).await?;
    assert!(matches!(
        m.send_system_message(&sid, "timer-queued".into()).await,
        Err(crate::sessions::SessionError::Busy)
    ));

    m.interrupt_session(&sid).await?;
    assert!(collect_turns(&mut rx, true, 0).await?.is_empty());
    assert_eq!(h.interrupts.load(Ordering::SeqCst), 1);

    assert_eq!(*h.log.lock().await, ["block"]);
    assert_state(m, &sid, Some(SessionStatus::Idle), &["user-held"]).await?;

    assert!(matches!(
        m.send_system_message(&sid, "timer-after-stop".into()).await,
        Err(crate::sessions::SessionError::Busy)
    ));
    assert_eq!(*h.log.lock().await, ["block"]);
    assert_state(m, &sid, Some(SessionStatus::Idle), &["user-held"]).await?;

    m.promote_queued_message(&sid, &held_id).await?;
    assert_eq!(collect_turns(&mut rx, false, 1).await?, [TurnKind::Chat]);
    assert_eq!(*h.log.lock().await, ["block", "user-held"]);
    assert_state(m, &sid, Some(SessionStatus::Idle), &[]).await?;

    m.send_system_message(&sid, "timer-after-stop".into())
        .await?;
    assert_eq!(collect_turns(&mut rx, false, 1).await?, [TurnKind::System]);
    assert_eq!(
        *h.log.lock().await,
        ["block", "user-held", "timer-after-stop"]
    );
    assert_state(m, &sid, Some(SessionStatus::Idle), &[]).await?;
    Ok(())
}

#[tokio::test]
async fn system_wake_during_healthy_turn_under_held_gate_returns_busy_instead_of_trapping()
-> TestResult {
    let h = harness().await?;
    let (m, (sid, mut rx)) = (&h.manager, open_session(&h).await?);

    start_blocked(m, &mut rx, &sid, false).await?;
    let held_id = queue_user(m, &sid, "user-held", false).await?;
    assert!(matches!(
        m.send_system_message(&sid, "timer-queued".into()).await,
        Err(crate::sessions::SessionError::Busy)
    ));
    m.interrupt_session(&sid).await?;
    assert!(collect_turns(&mut rx, true, 0).await?.is_empty());

    // 空闲搁置态到达的新唤醒 W3 必须显式返回 Busy，防止绕过 QueueGate::Held 乱序抢跑。
    assert!(matches!(
        m.send_system_message(&sid, "wake-w3".into()).await,
        Err(crate::sessions::SessionError::Busy)
    ));
    assert_state(m, &sid, Some(SessionStatus::Idle), &["user-held"]).await?;

    m.promote_queued_message(&sid, &held_id).await?;
    assert_eq!(collect_turns(&mut rx, false, 1).await?, [TurnKind::Chat]);
    assert_eq!(*h.log.lock().await, ["block", "user-held"]);

    // 解闸空闲后重试 W3 立即可执行。
    m.send_system_message(&sid, "wake-w3".into()).await?;
    assert_eq!(collect_turns(&mut rx, false, 1).await?, [TurnKind::System]);
    assert_eq!(*h.log.lock().await, ["block", "user-held", "wake-w3"]);
    Ok(())
}

#[tokio::test]
async fn system_wake_during_empty_queue_interrupting_window_returns_busy() -> TestResult {
    let h = harness().await?;
    let (m, (sid, mut rx)) = (&h.manager, open_session(&h).await?);

    // 1. 空队列下起一个在途阻塞回合，随后进入“已标记 interrupting 但尚未收到 TurnFinished”的收尾窗口。
    start_blocked(m, &mut rx, &sid, false).await?;
    let live = m.live_for(&sid).await?;
    {
        let mut state = live.inner.lock().await;
        assert_eq!(state.gate, QueueGate::Open);
        assert!(state.queue.is_empty());
        state
            .current_turn
            .as_mut()
            .ok_or("缺少在途回合")?
            .interrupting = true;
    }

    // 2. 该窗口内到达的系统唤醒必须返回 Busy，绝不压入随后会被切入 Held 的内存队列。
    assert!(matches!(
        m.send_system_message(&sid, "wake-in-window".into()).await,
        Err(crate::sessions::SessionError::Busy)
    ));

    // 3. 回合完成打断收尾后（空队列保持 Open），重试唤醒立即可正常执行。
    m.interrupt_session(&sid).await?;
    assert!(collect_turns(&mut rx, true, 0).await?.is_empty());
    m.send_system_message(&sid, "wake-in-window".into()).await?;
    assert_eq!(collect_turns(&mut rx, false, 1).await?, [TurnKind::System]);
    assert_eq!(*h.log.lock().await, ["block", "wake-in-window"]);

    Ok(())
}

#[tokio::test]
async fn promote_queued_while_busy_interrupts_and_runs_immediately() -> TestResult {
    let h = harness().await?;
    let (m, (sid, mut rx)) = (&h.manager, open_session(&h).await?);

    start_blocked(m, &mut rx, &sid, false).await?;
    let first_id = queue_user(m, &sid, "urgent-now", false).await?;
    let _second_id = queue_user(m, &sid, "follow-up", false).await?;
    assert_state(m, &sid, None, &["urgent-now", "follow-up"]).await?;

    // 忙态立即发送队首消息：先打断当前阻塞轮次，收尾后立刻执行该消息，再顺序续跑后续排队。
    m.promote_queued_message(&sid, &first_id).await?;
    assert_eq!(
        collect_turns(&mut rx, true, 2).await?,
        [TurnKind::Chat, TurnKind::Chat]
    );
    assert_eq!(h.interrupts.load(Ordering::SeqCst), 1);
    assert_eq!(*h.log.lock().await, ["block", "urgent-now", "follow-up"]);
    assert_state(m, &sid, Some(SessionStatus::Idle), &[]).await?;
    Ok(())
}

#[tokio::test]
async fn queue_previews_strip_images_but_cancel_and_launch_keep_originals() -> TestResult {
    use mesh_protocol::ImageAttachment;
    let h = harness().await?;
    let (m, (sid, mut rx)) = (&h.manager, open_session(&h).await?);
    start_blocked(m, &mut rx, &sid, false).await?;
    let image = ImageAttachment {
        name: "原图.png".into(),
        mime_type: "image/png".into(),
        data_base64: "YWJj".repeat(1024),
    };
    let (_, id) = m
        .send_message(&sid, "撤回", vec![image.clone()], false)
        .await?;
    m.send_message(&sid, "续跑", vec![image.clone()], false)
        .await?;
    let detail = m.get_session_detail(&sid, None).await?;
    let preview = ImageAttachment {
        data_base64: String::new(),
        ..image.clone()
    };
    assert_eq!(detail.queue.len(), 2);
    for item in &detail.queue {
        assert_eq!(item.images.as_slice(), std::slice::from_ref(&preview));
    }
    wait_event(
        &mut rx,
        |event| matches!(event, Event::QueueUpdated { queue, .. } if queue == &detail.queue),
    )
    .await?;
    let removed = m
        .cancel_queued_message(&sid, &id.ok_or("缺少队列 ID")?)
        .await?;
    assert_eq!(removed.text, "撤回");
    assert_eq!(removed.images.as_slice(), std::slice::from_ref(&image));
    m.respond_approval(&sid, "ap-1", ApprovalDecision::Allow, None)
        .await?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::UserMessage { text, images, ..  } if text == "续跑" && images.as_slice() == std::slice::from_ref(&image))
    }).await?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn update_queued_resume_queue_and_deny_with_reason_work_end_to_end() -> TestResult {
    let h = harness().await?;
    let (m, (sid, mut rx)) = (&h.manager, open_session(&h).await?);

    // 1. 阻塞等待审批时检查 pending_summary，拒绝并附带纠偏说明应自动入队/续跑。
    start_blocked(m, &mut rx, &sid, false).await?;
    let waiting = m.get_session_detail(&sid, None).await?;
    assert!(waiting.session.pending_summary.is_some());
    m.respond_approval(
        &sid,
        "ap-1",
        ApprovalDecision::Deny,
        Some("别改旧接口，换用新方案".into()),
    )
    .await?;
    let kinds = collect_turns(&mut rx, false, 2).await?;
    assert_eq!(kinds, [TurnKind::Chat]);
    assert_eq!(*h.log.lock().await, ["block", "别改旧接口，换用新方案"]);
    assert!(m.get_session(&sid).await?.pending_summary.is_none());

    // 2. 排队中支持原地编辑正文；打断进入搁置态后，一键 resume_queue 立即恢复出队。
    start_blocked(m, &mut rx, &sid, false).await?;
    let qid = queue_user(m, &sid, "旧草稿", false).await?;
    m.update_queued_message(&sid, &qid, "新草稿内容").await?;
    m.interrupt_session(&sid).await?;
    assert!(collect_turns(&mut rx, true, 0).await?.is_empty());
    let held_detail = m.get_session_detail(&sid, None).await?;
    assert!(held_detail.queue_held);
    assert_eq!(held_detail.queue[0].text, "新草稿内容");

    m.resume_queue(&sid).await?;
    assert_eq!(collect_turns(&mut rx, false, 1).await?, [TurnKind::Chat]);
    assert_eq!(
        *h.log.lock().await,
        ["block", "别改旧接口，换用新方案", "block", "新草稿内容"]
    );
    let done_detail = m.get_session_detail(&sid, None).await?;
    assert!(!done_detail.queue_held);
    assert!(done_detail.queue.is_empty());
    Ok(())
}

#[tokio::test]
async fn held_queue_survives_driver_reaping_and_resumes_only_on_user_input() -> TestResult {
    let h = harness().await?;
    let (m, (sid, mut rx)) = (&h.manager, open_session(&h).await?);
    start_blocked(m, &mut rx, &sid, false).await?;
    queue_user(m, &sid, "搁置消息", false).await?;
    m.mark_all_mcp_dirty().await;
    m.interrupt_session(&sid).await?;
    collect_turns(&mut rx, true, 0).await?;
    {
        let live = m.live_for(&sid).await?;
        let _action = tokio::time::timeout(Duration::from_secs(3), live.action.lock()).await?;
        let state = live.inner.lock().await;
        assert!(state.gate == QueueGate::Held && state.can_detach_driver());
        assert!(state.driver.is_none() && !state.mcp_dirty);
        assert!(!state.is_evictable());
    }
    m.wake_session(&sid).await?;
    assert_eq!(m.reap_idle_drivers(Duration::ZERO).await, 1);
    assert_state(m, &sid, Some(SessionStatus::Idle), &["搁置消息"]).await?;
    m.send_message(&sid, "主动继续", Vec::new(), false).await?;
    collect_turns(&mut rx, false, 2).await?;
    assert_eq!(*h.log.lock().await, ["block", "主动继续", "搁置消息"]);
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn stopping_cold_turn_with_installed_driver_settles_locally_and_rejects_wake() -> TestResult {
    let h = harness().await?;
    let (m, (sid, mut rx)) = (&h.manager, open_session(&h).await?);
    m.wake_session(&sid).await?;
    let live = m.live_for(&sid).await?;
    // 先预热驱动并在冷启动占位后再放回，同时用预热闸门卡住后台投递，
    // 精确复现「新驱动已安装但 send_turn 尚未获取 action 锁投递」的窗口。
    let init = live.driver_init.lock().await;
    {
        let _action = live.action.lock().await;
        let installed = live.inner.lock().await.driver.take();
        let spec = TurnSpec::chat("不应投递", Vec::new(), true);
        launch_turn_as(&m.engine, &live, spec, LaunchMode::Cold).await?;
        let mut state = live.inner.lock().await;
        assert!(state.driver.is_none() && state.cold_launching());
        state.driver = installed;
        assert!(state.driver.is_some() && state.cold_launching());
    }
    let held = queue_user(m, &sid, "待处理", false).await?;
    assert!(matches!(
        m.send_system_message(&sid, "系统提醒".into()).await,
        Err(crate::sessions::SessionError::Busy)
    ));
    let release = async {
        let result = collect_turns(&mut rx, true, 0).await;
        drop(init);
        result
    };
    let (stopped, interrupted) = tokio::join!(m.interrupt_session(&sid), release);
    stopped?;
    interrupted?;
    assert_eq!(h.interrupts.load(Ordering::SeqCst), 0);

    assert!(h.log.lock().await.is_empty());
    assert_state(m, &sid, Some(SessionStatus::Idle), &["待处理"]).await?;
    {
        let state = live.inner.lock().await;
        assert_eq!(state.gate, QueueGate::Held);
    }
    // 撤回最后一条用户消息即解除搁置。
    assert_eq!(m.cancel_queued_message(&sid, &held).await?.text, "待处理");
    assert_eq!(live.inner.lock().await.gate, QueueGate::Open);
    m.send_message(&sid, "主动恢复", Vec::new(), false).await?;
    assert_eq!(collect_turns(&mut rx, false, 1).await?, [TurnKind::Chat]);
    assert_eq!(*h.log.lock().await, ["主动恢复"]);
    let state = live.inner.lock().await;
    assert!(state.gate == QueueGate::Open && !state.cold_launching() && state.turn_id().is_none());
    drop(state);
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn send_and_resume_during_interrupt_tail_do_not_steer_or_rehold() -> TestResult {
    use crate::sessions::test_support::TestHub;
    use crate::sessions::test_support::fake_driver::{FakeDriver, FakeDriverConfig};
    use mesh_providers::{DriverEvent, SessionDriver};

    let tx_holder: Arc<std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<DriverEvent>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let holder_for_hook = Arc::clone(&tx_holder);
    let mut cfg = FakeDriverConfig::new(ProviderKind::Mock);
    cfg.native_steer = true;
    cfg.hang_on_interrupt = true;
    let log = Arc::clone(&cfg.log);
    let steered = Arc::clone(&cfg.steered);
    cfg.turn_hook = Some(Arc::new(move |ctx| {
        if ctx.text == "slow" {
            if let Ok(mut slot) = holder_for_hook.lock() {
                *slot = ctx.clone_tx();
            }
            ctx.emit(DriverEvent::TextDelta {
                text: "working".into(),
            });
            return Ok(true);
        }
        ctx.emit(DriverEvent::TextDelta {
            text: format!("done:{}", ctx.text),
        });
        ctx.finish(true);
        Ok(true)
    }));
    let hub = TestHub::with_drivers(
        "interrupt-tail",
        vec![Arc::new(FakeDriver::from_config(cfg)) as Arc<dyn SessionDriver>],
    )
    .await?;
    let m = &hub.manager;
    let mut rx = m.subscribe();
    let s = m.create_session(mock_params(hub.cwd(), None, None)).await?;
    let emit_interrupted = || {
        if let Ok(guard) = tx_holder.lock()
            && let Some(tx) = guard.as_ref()
        {
            let _ = tx.send(DriverEvent::TurnFinished {
                ok: false,
                interrupted: true,
                error: None,
                usage: None,
            });
        }
    };

    // 场景 1：空队列点停止进入 interrupting 收尾窗口后紧接着发消息（steer=true）-> 不得插话进旧轮次，且收尾后自动续跑。
    m.send_message(&s.id, "slow", Vec::new(), false).await?;
    wait_event(&mut rx, |e| matches!(e, Event::TextDelta { .. })).await?;
    m.interrupt_session(&s.id).await?;
    let (queued, qid) = m
        .send_message(&s.id, "after-stop", Vec::new(), true)
        .await?;
    assert!(queued && qid.is_some());
    assert!(
        steered.lock().await.is_empty(),
        "打断收尾期不得误插话进旧轮次"
    );
    emit_interrupted();
    assert_eq!(collect_turns(&mut rx, true, 1).await?, [TurnKind::Chat]);
    assert_eq!(*log.lock().await, ["slow", "after-stop"]);
    assert_state(m, &s.id, Some(SessionStatus::Idle), &[]).await?;

    // 场景 2：有排队时点停止（进入 Held + interrupting），在旧轮次收尾前点「继续排队」-> 收尾后不得再次翻回 Held。
    m.send_message(&s.id, "slow", Vec::new(), false).await?;
    wait_event(&mut rx, |e| matches!(e, Event::TextDelta { .. })).await?;
    queue_user(m, &s.id, "resume-me", false).await?;
    m.interrupt_session(&s.id).await?;
    assert!(m.get_session_detail(&s.id, None).await?.queue_held);
    m.resume_queue(&s.id).await?;
    assert!(!m.get_session_detail(&s.id, None).await?.queue_held);
    emit_interrupted();
    assert_eq!(collect_turns(&mut rx, true, 1).await?, [TurnKind::Chat]);
    assert_eq!(
        *log.lock().await,
        ["slow", "after-stop", "slow", "resume-me"]
    );
    let detail = m.get_session_detail(&s.id, None).await?;
    assert!(!detail.queue_held && detail.queue.is_empty());
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn deny_with_reason_prechecks_queue_budget_before_resolving_approval() -> TestResult {
    let h = harness().await?;
    let (m, (sid, mut rx)) = (&h.manager, open_session(&h).await?);
    start_blocked(m, &mut rx, &sid, false).await?;
    let mut first_qid = None;
    for i in 0..crate::sessions::queue_state::MAX_QUEUE_LEN {
        let qid = queue_user(m, &sid, &format!("占满-{i}"), false).await?;
        if first_qid.is_none() {
            first_qid = Some(qid);
        }
    }
    // 队列已满时带附言拒绝审批必须在发 Deny 前被拒，且原审批保持待决以便重试。
    assert!(matches!(
        m.respond_approval(&sid, "ap-1", ApprovalDecision::Deny, Some("纠偏".into()))
            .await,
        Err(crate::sessions::SessionError::InvalidInput(_))
    ));
    let mid = m.get_session_detail(&sid, None).await?;
    assert_eq!(mid.pending_approvals.len(), 1);
    assert_eq!(mid.pending_approvals[0].id, "ap-1");

    // 取消一条后重试拒绝附言应成功收敛。
    m.cancel_queued_message(&sid, &first_qid.ok_or("缺少队列 ID")?)
        .await?;
    m.respond_approval(&sid, "ap-1", ApprovalDecision::Deny, Some("纠偏".into()))
        .await?;
    let after = m.get_session_detail(&sid, None).await?;
    assert!(after.pending_approvals.is_empty());
    m.shutdown_all().await;
    Ok(())
}

/// 直接发送、插话、排队后自动出队、立即发送四条路径都带回客户端发送键。
#[tokio::test]
async fn send_key_follows_message_through_every_path() -> TestResult {
    use crate::sessions::test_support::TestHub;
    use crate::sessions::test_support::fake_driver::{FakeDriver, FakeDriverConfig};
    use mesh_providers::{DriverEvent, SessionDriver};

    let held = Arc::new(std::sync::Mutex::new(None));
    let hold = Arc::clone(&held);
    let mut cfg = FakeDriverConfig::new(ProviderKind::Mock);
    cfg.native_steer = true;
    cfg.steer_hook = Some(Arc::new(|ctx| {
        for (id, waiting) in [("k-seen", true), ("k-seen", false), ("k-steer", true)] {
            ctx.emit(DriverEvent::SteerWaiting {
                id: id.into(),
                waiting,
            });
        }
        Ok(true)
    }));
    cfg.turn_hook = Some(Arc::new(move |ctx| {
        ctx.emit(DriverEvent::TextDelta { text: "答".into() });
        if ctx.text == "直发" {
            if let Ok(mut slot) = hold.lock() {
                *slot = ctx.clone_tx();
            }
        } else {
            ctx.finish(true);
        }
        Ok(true)
    }));
    let hub = TestHub::with_drivers(
        "send-key",
        vec![Arc::new(FakeDriver::from_config(cfg)) as Arc<dyn SessionDriver>],
    )
    .await?;
    let m = &hub.manager;
    let mut rx = m.subscribe();
    let sid = m
        .create_session(mock_params(hub.cwd(), None, None))
        .await?
        .id;
    m.send_observed(&sid, "直发", Vec::new(), false, None, Some("k-send"))
        .await?;
    wait_event(&mut rx, |e| matches!(e, Event::TextDelta { .. })).await?;
    let turn = m.observed_turn(&sid).await?;
    m.send_observed(
        &sid,
        "插话",
        Vec::new(),
        true,
        turn.as_deref(),
        Some("k-steer"),
    )
    .await?;
    m.send_observed(&sid, "排队", Vec::new(), false, None, Some("k-queue"))
        .await?;
    let detail = m.get_session_detail(&sid, None).await?;
    assert_eq!(detail.queue[0].send_key.as_deref(), Some("k-queue"));
    if let Ok(slot) = held.lock()
        && let Some(tx) = slot.as_ref()
    {
        let _ = tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
    }
    let mut unseen = Vec::new();
    wait_event(&mut rx, |e| {
        if let Event::TurnFinished { unseen_steers, .. } = e {
            unseen.push(unseen_steers.clone());
        }
        unseen.len() == 2
    })
    .await?;
    assert_eq!(
        unseen,
        [vec!["k-steer".to_owned()], Vec::new()],
        "只退回模型没看到的插话，且不带到下一轮"
    );
    let keys: Vec<_> = m
        .get_session_detail(&sid, None)
        .await?
        .events
        .into_iter()
        .filter_map(|env| match env.event {
            Event::UserMessage { text, send_key, .. }
            | Event::UserSteered { text, send_key, .. } => Some((text, send_key)),
            _ => None,
        })
        .collect();
    assert_eq!(
        keys,
        [("直发", "k-send"), ("插话", "k-steer"), ("排队", "k-queue")]
            .map(|(t, k)| (t.to_owned(), Some(k.to_owned())))
    );
    m.shutdown_all().await;
    Ok(())
}
