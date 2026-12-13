//! 活跃会话状态单元测试：休眠时钟推进、忙时延迟重建与交接首轮打断保留原生线程边界。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{PermissionMode, ProviderKind, Session, SessionStatus};

use super::LiveSession;
use crate::sessions::handoff::PendingHandoff;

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
        agent_profiles: None,
        handoff_after_seq: None,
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

#[test]
fn handoff_interrupt_preserves_progressed_thread_and_rolls_back_early_interrupt() {
    // 1. 交接首轮已建立原生线程并产出内容/工具进展后被用户手动停止：保留新线程，不触发二次线程切换。
    let mut s = sample_session();
    s.external_id = Some("new-ext-1".into());
    s.handoff_after_seq = Some(0);
    s.status = SessionStatus::Running;
    let live = LiveSession::new(s);
    let mut state = live.inner.blocking_lock();
    state.turn_id = Some("t-1".into());
    state.in_flight_handoff = Some(PendingHandoff::stub_for_test());
    state.turn_progressed = true;
    let fin = state
        .finish_turn_state(false, true)
        .unwrap_or_else(|| unreachable!("turn_id 已设置"));
    assert!(!fin.reset_failed_handoff_driver);
    assert_eq!(state.session.external_id.as_deref(), Some("new-ext-1"));
    assert!(state.session.handoff_after_seq.is_none());
    assert!(state.pending_handoff.is_none());

    // 2. 交接首轮尚未产生任何进展即被打断，或失败结束：回滚交接并重置驱动，确保历史不丢失。
    state.session.status = SessionStatus::Running;
    state.session.external_id = Some("new-ext-2".into());
    state.session.handoff_after_seq = Some(0);
    state.turn_id = Some("t-2".into());
    state.in_flight_handoff = Some(PendingHandoff::stub_for_test());
    state.turn_progressed = false;
    let fin_early = state
        .finish_turn_state(false, true)
        .unwrap_or_else(|| unreachable!("turn_id 已设置"));
    assert!(fin_early.reset_failed_handoff_driver);
    assert!(state.session.external_id.is_none());
    assert_eq!(state.session.handoff_after_seq, Some(0));
    assert!(state.pending_handoff.is_some());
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
