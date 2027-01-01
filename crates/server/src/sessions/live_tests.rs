//! 活跃会话状态单元测试：休眠时钟推进、驱逐与驱动空闲判定边界、忙时延迟重建。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    Event, PermissionMode, ProviderKind, QueuedMessage, Session, SessionStatus, TurnKind,
};

use super::LiveSession;
use crate::sessions::queue_state::{Next, QueueGate};
use crate::sessions::telemetry::ActiveTurn;

fn sample_session() -> Session {
    Session {
        id: "s1".into(),
        title: "测试".into(),
        provider: ProviderKind::Mock,
        model: "mock-fast".into(),
        effort: None,
        fast: false,
        thinking: true,
        context_tier: None,
        agent_models: Default::default(),
        permission: PermissionMode::Auto,
        cwd: Some("/tmp".into()),
        status: SessionStatus::Idle,
        created_at: 1_000,
        updated_at: 1_000,
        archived: false,
        unread: false,
        pinned_at: None,
        parent_id: None,
        external_id: None,
        context_used: None,
        context_limit: 0,
        auto_compact_threshold: None,
        process_alive: true,
        pending_summary: None,
        last_user_message_at: 0,
    }
}

#[test]
fn mark_active_and_idle_elapsed_cover_wall_clock_advance() {
    let live = LiveSession::new(sample_session());
    let mut state = live.inner.blocking_lock();
    state.mark_active(10_000);
    assert_eq!(state.last_active_at, 10_000);
    // 模拟 macOS 休眠唤醒：单调时钟几乎未走，但墙钟已推进 20 分钟。
    let after_sleep = 10_000 + 20 * 60 * 1_000;
    assert!(state.idle_elapsed(after_sleep) >= Duration::from_secs(20 * 60));
    // 若系统时间回调，不产生负值，仍按单调时钟保底。
    assert!(state.idle_elapsed(5_000) < Duration::from_secs(5));
}

fn queued(id: &str) -> QueuedMessage {
    QueuedMessage {
        id: id.into(),
        text: id.into(),
        images: Vec::new(),
        queued_at: 1_000,
    }
}

#[test]
fn evictable_and_driver_detach_guards_follow_queue_gate_and_system_queue() {
    let live = LiveSession::new(sample_session());
    let mut state = live.inner.blocking_lock();
    assert!(state.is_evictable());
    assert!(state.can_detach_driver());

    // 提升中的队首消息必然会自动启动，驱动不可回收；搁置的用户队列则允许回收但不可驱逐。
    state.queue.push_back(queued("q-1"));
    state.gate = QueueGate::Promoting;
    assert!(!state.is_evictable() && !state.can_detach_driver());
    state.gate = QueueGate::Held;
    assert!(!state.is_evictable() && state.can_detach_driver());
    state.queue.clear();
    state.gate = QueueGate::Open;

    state.system_queue.push_back("wake".into());
    assert!(!state.is_evictable() && !state.can_detach_driver());
    // 搁置态下系统唤醒同样暂停自动续跑，驱动可回收但会话不可驱逐。
    state.gate = QueueGate::Held;
    assert!(state.can_detach_driver() && !state.is_evictable());
    state.gate = QueueGate::Open;
    // 续跑失败后的 Error 态不再自动重试系统唤醒，驱动必须可回收（队列内容保留待用户下次发送）。
    state.session.status = SessionStatus::Error;
    assert!(state.can_detach_driver() && !state.is_evictable());
}

#[test]
fn take_next_prefers_promoted_then_user_queue_then_merged_system_wakes() {
    let live = LiveSession::new(sample_session());
    let mut state = live.inner.blocking_lock();
    state.queue.extend([queued("a"), queued("b"), queued("c")]);
    state
        .system_queue
        .extend(["s1".to_owned(), "s2".to_owned()]);

    // 搁置态下用户队列与系统唤醒均不自动续跑。
    state.gate = QueueGate::Held;
    assert!(matches!(state.take_next(), Next::Idle));
    assert_eq!(state.system_queue.len(), 2);

    // 提升后队首优先，随后闸门回到 Open 并按 FIFO 续跑。
    state.gate = QueueGate::Promoting;
    assert!(matches!(state.take_next(), Next::User { msg, resume: true } if msg.id == "a"));
    assert_eq!(state.queue.pop_front().map(|m| m.id).as_deref(), Some("a"));
    state.gate = QueueGate::Open;
    assert!(matches!(state.take_next(), Next::User { msg, resume: false } if msg.id == "b"));

    state.queue.pop_front();
    // 入库前失败的消息仍在队首。
    let next = state.take_next();
    state.restore(next);
    assert_eq!(state.queue.front().map(|m| m.id.as_str()), Some("c"));
    // 已被提升的队首不可再撤回。
    state.gate = QueueGate::Promoting;
    assert!(state.take_queued("c").is_err());

    // 用户队列排空后，Open 态才把积压的系统唤醒合并为一轮。
    assert!(matches!(state.take_next(), Next::User { msg, resume: true } if msg.id == "c"));
    state.queue.pop_front();
    assert!(matches!(state.take_next(), Next::System(text) if text == "s1\n\ns2"));
    assert!(matches!(state.take_next(), Next::Idle));
}

#[tokio::test]
async fn wake_while_busy_defers_auto_compact_rebuild_until_idle()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::sessions::test_support::TestHub;
    use std::collections::BTreeMap;
    let hub = TestHub::with_mock("live").await?;
    let mut s = sample_session();
    s.cwd = None;
    hub.store.save_session(&s).await?;
    let manager = &hub.manager;
    manager.wake_session(&s.id).await?;
    let live = manager.live_for(&s.id).await?;
    let first = {
        let mut st = live.inner.lock().await;
        assert_eq!(st.driver_gen, 1);
        assert_eq!(st.applied_auto_compact, None);
        st.session.status = SessionStatus::Running;
        st.driver.clone().ok_or("缺少已启动驱动")?
    };
    // 忙中压缩参数变化（如首轮上报窗口改变换算结果）：重复 wake 不得重建并中断当前驱动。
    let cfg = BTreeMap::from([(ProviderKind::Mock, "85%".into())]);
    manager.set_auto_compact(cfg).await;
    manager.wake_session(&s.id).await?;
    {
        let mut st = live.inner.lock().await;
        assert_eq!(st.driver_gen, 1);
        assert_eq!(st.applied_auto_compact, None);
        let cur = st.driver.as_ref().ok_or("驱动被意外卸载")?;
        assert!(Arc::ptr_eq(&first, cur));
        st.session.status = SessionStatus::Idle;
    }
    // 回到空闲后再次唤醒，延迟生效并重建为新压缩参数。
    manager.wake_session(&s.id).await?;
    let st = live.inner.lock().await;
    assert_eq!(st.driver_gen, 3);
    assert!(!Arc::ptr_eq(
        &first,
        st.driver.as_ref().ok_or("驱动未重建")?
    ));
    assert_eq!(st.applied_auto_compact.as_deref(), Some("85%"));
    drop(st);
    manager.shutdown_all().await;
    Ok(())
}

#[test]
fn finish_turn_state_clears_stale_watermark_only_when_compaction_actually_happened() {
    // (ok, interrupted, boundary_emitted, measured_post) -> (清空水位, 补发兜底边界)
    let cases = [
        ((true, false, false, false), (true, true)),
        ((true, false, true, false), (true, false)),
        ((true, false, true, true), (false, false)),
        ((false, true, true, false), (true, false)),
        ((false, false, true, false), (true, false)),
        ((false, true, false, false), (false, false)),
        ((false, false, false, false), (false, false)),
    ];
    for ((ok, interrupted, boundary, measured), (cleared, fallback)) in cases {
        let mut session = sample_session();
        session.status = SessionStatus::Running;
        session.context_used = Some(900);
        let live = LiveSession::new(session);
        let mut state = live.inner.blocking_lock();
        let turn = ActiveTurn::new("t".into(), TurnKind::Compact, &state.session, false, false);
        state.current_turn = Some(turn);
        if let Some(compact) = state.current_turn.as_mut().and_then(|t| t.compact.as_mut()) {
            compact.boundary_emitted = boundary;
            compact.measured_post = measured;
        }
        let finished = state
            .finish_turn_state(ok, interrupted)
            .expect("应有回合可收尾");
        let case = (ok, interrupted, boundary, measured);
        assert_eq!(finished.session.context_used.is_none(), cleared, "{case:?}");
        assert_eq!(finished.emit_compact_boundary, fallback, "{case:?}");
        assert!(state.current_turn.is_none(), "收尾后不得残留回合状态");
    }
}

#[tokio::test]
async fn dirty_driver_is_kept_by_prepare_and_retired_with_offline_snapshot_by_ensure()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::sessions::test_support::TestHub;
    let hub = TestHub::with_mock("live").await?;
    let mut s = sample_session();
    s.cwd = None;
    hub.store.save_session(&s).await?;
    let manager = &hub.manager;
    manager.wake_session(&s.id).await?;
    let live = manager.live_for(&s.id).await?;
    let gen_before = {
        let mut st = live.inner.lock().await;
        st.mcp_dirty = true;
        st.driver_gen
    };

    // 预检只判断是否需要冷启动，绝不提前摘除旧驱动或吞掉离线快照。
    assert!(live.prepare_cold_launch(&manager.engine).await?);
    {
        let st = live.inner.lock().await;
        assert!(st.driver.is_some() && st.session.process_alive);
        assert_eq!(st.driver_gen, gen_before);
    }

    let mut rx = manager.subscribe();
    live.ensure_driver(&manager.engine).await?;
    let mut offline_seen = false;
    while let Ok(env) = rx.try_recv() {
        offline_seen |=
            matches!(&env.event, Event::SessionUpdated { session } if !session.process_alive);
    }
    assert!(offline_seen, "旧驱动退役必须持久化广播 process_alive=false");
    assert!(live.inner.lock().await.driver_gen > gen_before);
    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn deferred_question_allows_driver_detach_and_rebuild_without_evicting_session()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::sessions::test_support::TestHub;
    use mesh_protocol::{QuestionItem, QuestionRequest};

    let hub = TestHub::with_mock("deferred-q").await?;
    let mut s = sample_session();
    s.cwd = None;
    hub.store.save_session(&s).await?;
    let manager = &hub.manager;
    manager.wake_session(&s.id).await?;
    let live = manager.live_for(&s.id).await?;

    let make_question = |id: &str, deferred: bool| QuestionRequest {
        id: id.into(),
        session_id: s.id.clone(),
        items: vec![QuestionItem {
            id: "i1".into(),
            prompt: "请确认".into(),
            options: Vec::new(),
            multi_select: false,
        }],
        deferred,
        awaiting_parent: false,
        created_at: 1_000,
    };

    // 1) 仅存在 deferred: true 异步提问：可卸载/重建脏驱动，但绝不驱逐内存会话。
    let gen_before = {
        let mut st = live.inner.lock().await;
        st.pending_questions.push(make_question("q-def", true));
        st.mcp_dirty = true;
        assert!(st.can_detach_driver());
        assert!(!st.is_evictable());
        st.driver_gen
    };
    live.ensure_driver(&manager.engine).await?;
    {
        let st = live.inner.lock().await;
        assert!(
            st.driver_gen > gen_before,
            "仅挂异步提问时脏驱动必须允许重建"
        );
        assert_eq!(st.pending_questions.len(), 1);
    }

    // 2) 存在 deferred: false 阻塞提问：既不可卸载也不可重建在用驱动，且不可驱逐。
    let gen_blocking = {
        let mut st = live.inner.lock().await;
        st.pending_questions.push(make_question("q-blk", false));
        st.mcp_dirty = true;
        assert!(!st.can_detach_driver());
        assert!(!st.is_evictable());
        st.driver_gen
    };
    live.ensure_driver(&manager.engine).await?;
    assert_eq!(
        live.inner.lock().await.driver_gen,
        gen_blocking,
        "阻塞提问挂起期间驱动视为在用，不得提前重建"
    );
    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn consecutive_agent_exits_circuit_breaks_queue_on_second_crash_and_resets_on_success()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::sessions::test_support::TestHub;
    use crate::sessions::test_support::events::wait_event;
    use crate::sessions::test_support::fake_driver::{FakeDriver, FakeDriverConfig, TxSlot};
    use mesh_protocol::ErrorCode;
    use mesh_providers::DriverEvent;
    use tokio::sync::Mutex;

    let sent = Arc::new(Mutex::new(Vec::new()));
    let held_slot: Arc<std::sync::Mutex<Option<TxSlot>>> = Arc::new(std::sync::Mutex::new(None));
    let hook_slot = Arc::clone(&held_slot);
    let driver = Arc::new(FakeDriver::from_config(FakeDriverConfig {
        log: Arc::clone(&sent),
        turn_hook: Some(Arc::new(move |ctx| {
            if ctx.text == "CRASH_HOLD" {
                if let Ok(mut guard) = hook_slot.lock() {
                    *guard = Some(Arc::clone(ctx.tx_slot));
                }
                ctx.emit(DriverEvent::ApprovalRequested {
                    approval_id: "ap-crash".into(),
                    tool_name: "shell".into(),
                    summary: "等待".into(),
                    detail: None,
                });
                return Ok(true);
            }
            if ctx.text.ends_with("CRASH_2") {
                ctx.close();
                return Ok(true);
            }
            Ok(false)
        })),
        ..FakeDriverConfig::new(ProviderKind::Mock)
    }));
    let hub = TestHub::with_drivers("exit-cb", vec![driver]).await?;
    let m = &hub.manager;
    let mut rx = m.subscribe();
    let s = hub
        .create_session(ProviderKind::Mock, None, Some("熔断测试"), None)
        .await?;

    m.send_message(&s.id, "CRASH_HOLD", Vec::new(), false)
        .await?;
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::ApprovalRequested { .. })
    })
    .await?;
    m.send_message(&s.id, "CRASH_2", Vec::new(), false).await?;
    m.send_message(&s.id, "SPARED_3", Vec::new(), false).await?;

    // 第 1 次崩溃保留单次自动恢复：自动出队并启动 CRASH_2；随后 CRASH_2 第 2 次崩溃触发熔断搁置 SPARED_3。
    if let Ok(mut guard) = held_slot.lock()
        && let Some(slot) = guard.take()
        && let Ok(mut tx) = slot.lock()
    {
        let _ = tx.take();
    }
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::TurnFinished { error: Some(ref err), .. } if err.code == ErrorCode::AgentExited)
    })
    .await?;
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::TurnFinished { error: Some(ref err), .. } if err.code == ErrorCode::AgentExited)
    })
    .await?;

    let live = m.live_for(&s.id).await?;
    {
        let st = live.inner.lock().await;
        assert_eq!(st.consecutive_agent_exits, 2);
        assert_eq!(st.gate, QueueGate::Held);
        assert_eq!(st.queue.len(), 1);
        assert_eq!(st.queue[0].text, "SPARED_3");
    }
    assert!(
        !sent.lock().await.iter().any(|t| t.contains("SPARED_3")),
        "第 2 次连续崩溃熔断后绝不得继续烧空排队消息"
    );

    // 用户发送新消息成功完成后，连续崩溃计数清零并恢复消费 SPARED_3。
    m.send_message(&s.id, "RECOVER_OK", Vec::new(), false)
        .await?;
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert_eq!(live.inner.lock().await.consecutive_agent_exits, 0);
    m.shutdown_all().await;
    Ok(())
}

#[test]
fn refresh_from_stored_updates_all_fields_and_preserves_concurrent_mark_read() {
    let mut initial = sample_session();
    initial.title = "旧标题".into();
    initial.unread = true;
    initial.updated_at = 2_000;
    let live = LiveSession::new(initial);

    // 1) 未发生并发已读（session_rev == 0）：完整刷新标题、置顶、归档、未读与 last_active_at。
    {
        let mut st = live.inner.blocking_lock();
        let mut latest = st.session.clone();
        latest.title = "新标题".into();
        latest.pinned_at = Some(3_000);
        latest.updated_at = 3_500;
        latest.unread = true;
        st.refresh_from_stored(latest);
        assert_eq!(st.session.title, "新标题");
        assert_eq!(st.session.pinned_at, Some(3_000));
        assert!(st.session.unread);
        assert_eq!(st.last_active_at, 3_500);
    }

    // 2) 入表窗口内并发 mark_session_read（不持 action 锁，将 unread 置 false 且推进 session_rev）：
    //    复核刷新其他字段的同时保留 unread = false，且不回退 last_active_at。
    {
        let mut st = live.inner.blocking_lock();
        st.session.unread = false;
        let _ = st.snapshot();
        let mut latest = st.session.clone();
        latest.title = "最新标题".into();
        latest.unread = true;
        latest.updated_at = 3_000;
        st.refresh_from_stored(latest);
        assert_eq!(st.session.title, "最新标题");
        assert!(!st.session.unread, "并发已读状态不得被陈旧快照覆盖");
        assert_eq!(st.last_active_at, 3_500);
    }
}

#[tokio::test]
async fn reset_context_on_finish_clears_used_and_limit_and_second_compact_refreshes_pre_used()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::sessions::telemetry::on_context;
    use crate::sessions::test_support::TestHub;
    use mesh_protocol::ContextResetKind;

    let hub = TestHub::with_mock("r2-ctx").await?;
    let s = hub
        .create_session(mesh_protocol::ProviderKind::Mock, None, None, None)
        .await?;
    let live = hub.manager.live_for(&s.id).await?;
    {
        let mut st = live.inner.lock().await;
        st.begin_test_turn("t1");
        st.session.context_used = Some(200_000);
        st.session.context_limit = 500_000;
        if let Some(turn) = st.current_turn.as_mut() {
            turn.reset_context_on_finish = true;
        }
        let fin = st.finish_turn_state(true, false).ok_or("应有回合收尾")?;
        assert_eq!(fin.session.context_used, None);
        assert_eq!(fin.session.context_limit, 0);
    }

    // 同一长回合第一次自动压缩后（measured_post=true），再次收到 Compact 须以当前水位重建 pre_used。
    {
        let mut st = live.inner.lock().await;
        st.begin_test_turn("t2");
        st.session.context_used = Some(200_000);
    }
    on_context(
        &hub.manager.engine,
        &live,
        Some(30_000),
        None,
        Some(ContextResetKind::Compact),
    )
    .await?;
    on_context(&hub.manager.engine, &live, Some(120_000), None, None).await?;
    // 第二次自动压缩前水位为 120_000：若未重建则 pre_used 仍为 200_000，膨胀值 150_000 会被误接受。
    on_context(
        &hub.manager.engine,
        &live,
        Some(150_000),
        None,
        Some(ContextResetKind::Compact),
    )
    .await?;
    {
        let st = live.inner.lock().await;
        let compact = st
            .current_turn
            .as_ref()
            .and_then(|t| t.compact.as_ref())
            .ok_or("缺少压缩追踪")?;
        assert_eq!(compact.pre_used, Some(120_000));
        assert_eq!(st.session.context_used, None);
    }
    hub.manager.shutdown_all().await;
    Ok(())
}
