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
    assert_eq!(state.gate, QueueGate::Open);
    assert!(matches!(state.take_next(), Next::User { msg, resume: false } if msg.id == "b"));

    // 入库前失败的消息放回队首，原顺序不变。
    let next = state.take_next();
    state.restore(next);
    assert_eq!(state.queue.front().map(|m| m.id.as_str()), Some("c"));
    // 已被提升的队首不可再撤回。
    state.gate = QueueGate::Promoting;
    assert!(state.take_queued("c").is_err());

    // 用户队列排空后，Open 态才把积压的系统唤醒合并为一轮。
    assert!(matches!(state.take_next(), Next::User { msg, resume: true } if msg.id == "c"));
    assert!(matches!(state.take_next(), Next::System(text) if text == "s1\n\ns2"));
    assert!(matches!(state.take_next(), Next::Idle));
}

#[tokio::test]
async fn wake_while_busy_defers_auto_compact_rebuild_until_idle()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::sessions::SessionManager;
    use crate::storage::{SqliteStore, Store};
    use std::collections::BTreeMap;
    let root = std::env::temp_dir().join(format!("mesh-live-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await?;
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let mut s = sample_session();
    s.cwd = None;
    store.save_session(&s).await?;
    let mut reg = mesh_providers::ProviderRegistry::new();
    reg.register(Arc::new(mesh_providers::MockDriver::new()));
    let manager = SessionManager::new(store, Arc::new(reg), root.clone());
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
    let _ = tokio::fs::remove_dir_all(&root).await;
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
    use crate::sessions::SessionManager;
    use crate::storage::{SqliteStore, Store};
    let root = std::env::temp_dir().join(format!("mesh-live-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await?;
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let mut s = sample_session();
    s.cwd = None;
    store.save_session(&s).await?;
    let mut reg = mesh_providers::ProviderRegistry::new();
    reg.register(Arc::new(mesh_providers::MockDriver::new()));
    let manager = SessionManager::new(store, Arc::new(reg), root.clone());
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
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}
