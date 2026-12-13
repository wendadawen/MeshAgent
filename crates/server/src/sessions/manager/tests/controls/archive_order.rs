//! 双端并发归档/恢复顺序性与级联子项失败重试回归测试（事件驱动门控、无固定等待）。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{Event, SessionStatus};

use super::super::extra::mock_params;
use super::{TestResult, dispatch_collab_round, harness, spawn_child, start_blocked, wait_ev};
use crate::sessions::{SessionError, SessionManager};
use crate::storage::Store;

/// 等待同一主会话的并发归档/恢复调用拿到同一把按会话串行锁并进入排队。
async fn wait_archive_waiter(m: &SessionManager, session_id: &str) -> TestResult {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let queued = {
                let locks = m.archive_locks.lock().await;
                locks
                    .get(session_id)
                    .is_some_and(|weak| weak.strong_count() >= 2)
            };
            if queued {
                break;
            }
            tokio::task::yield_now().await;
        }
        tokio::task::yield_now().await;
    })
    .await
    .map_err(|_| format!("等待会话 {session_id} 归档排队超时"))?;
    Ok(())
}

async fn wait_archived_state(
    rx: &mut tokio::sync::broadcast::Receiver<mesh_protocol::EventEnvelope>,
    session_id: &str,
    archived: bool,
) -> TestResult {
    wait_ev(
        rx,
        session_id,
        |e| matches!(e, Event::SessionUpdated { session } if session.archived == archived),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn concurrent_archive_and_restore_serialize_without_interleaving_or_global_block()
-> TestResult {
    let h = harness().await?;
    let m = Arc::new(h.manager);
    let mut rx = m.subscribe();
    let cwd = Some(h.dir.to_string_lossy().into_owned());

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let other_parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    spawn_child(&m, &parent.id, "协作 A", cwd.clone()).await?;
    spawn_child(&m, &parent.id, "协作 B", cwd).await?;
    // 同毫秒创建时顺序由 ID 决定。锁住实际级联首项，才能保证第二项在脱离前尚未被处理。
    let children = h.store.list_child_sessions(&parent.id, false).await?;
    let [first, second] = children.as_slice() else {
        return Err("应有两个直属协作会话".into());
    };
    let child_keep = first.id.clone();
    let child_detach = second.id.clone();

    start_blocked(&m, &mut rx, &parent.id).await?;
    start_blocked(&m, &mut rx, &child_detach).await?;
    dispatch_collab_round(
        &m,
        &h.store,
        &mut rx,
        (&parent.id, &child_keep),
        1,
        "block",
        false,
    )
    .await?;

    // 1) 归档先启动、恢复随后到达：在级联停子前挂住 child_keep.action，验证：
    //    - 无全局串行：无关主会话 other_parent 可立即完成归档；
    //    - 无跨主/子死锁：child_detach 可在中途独立且不被旧父触碰；
    //    - 双端顺序一致：并发恢复排队等待归档完整收尾后再恢复主和直属子，绝不交错。
    let keep_live = m.live_for(&child_keep).await?;
    let keep_gate = keep_live.action.lock().await;

    let archive_task = tokio::spawn({
        let (m, pid) = (Arc::clone(&m), parent.id.clone());
        async move { m.archive_session(&pid, true).await }
    });
    wait_archived_state(&mut rx, &parent.id, true).await?;

    assert!(m.archive_session(&other_parent.id, true).await?.archived);
    assert!(m.detach_session(&child_detach).await?.parent_id.is_none());

    let restore_task = tokio::spawn({
        let (m, pid) = (Arc::clone(&m), parent.id.clone());
        async move { m.archive_session(&pid, false).await }
    });
    wait_archive_waiter(&m, &parent.id).await?;
    assert!(!restore_task.is_finished());
    assert!(m.get_session(&parent.id).await?.archived);

    drop(keep_gate);
    drop(keep_live);
    let archived_res = tokio::time::timeout(Duration::from_secs(3), archive_task).await???;
    let restored_res = tokio::time::timeout(Duration::from_secs(3), restore_task).await???;
    assert!(archived_res.archived);
    assert!(!restored_res.archived);

    assert!(!m.get_session(&parent.id).await?.archived);
    let keep_after = m.get_session(&child_keep).await?;
    assert!(!keep_after.archived && keep_after.status == SessionStatus::Idle);
    assert!(m.driver_of(&child_keep).await.is_none());
    assert!(
        h.store
            .list_collab_turns(&parent.id, None, true)
            .await?
            .is_empty()
    );
    let detached_after = m.get_session(&child_detach).await?;
    assert!(
        detached_after.parent_id.is_none()
            && !detached_after.archived
            && detached_after.status == SessionStatus::WaitingApproval
    );

    // 2) 反向交错：已归档主会话先恢复、中途并发再次归档，最终主和直属子必须统一落回已归档。
    assert!(m.archive_session(&parent.id, true).await?.archived);
    // 不消费上一阶段已结束的恢复事件。
    let mut rx = m.subscribe();
    let keep_live = m.live_for(&child_keep).await?;
    let keep_gate = keep_live.action.lock().await;

    let restore_task = tokio::spawn({
        let (m, pid) = (Arc::clone(&m), parent.id.clone());
        async move { m.archive_session(&pid, false).await }
    });
    wait_archived_state(&mut rx, &parent.id, false).await?;

    assert!(!m.archive_session(&other_parent.id, false).await?.archived);

    let archive_task = tokio::spawn({
        let (m, pid) = (Arc::clone(&m), parent.id.clone());
        async move { m.archive_session(&pid, true).await }
    });
    wait_archive_waiter(&m, &parent.id).await?;
    assert!(!archive_task.is_finished());
    assert!(!m.get_session(&parent.id).await?.archived);

    drop(keep_gate);
    drop(keep_live);
    let restored_res = tokio::time::timeout(Duration::from_secs(3), restore_task).await???;
    let archived_res = tokio::time::timeout(Duration::from_secs(3), archive_task).await???;
    assert!(!restored_res.archived);
    assert!(archived_res.archived);
    assert!(m.get_session(&parent.id).await?.archived);
    assert!(m.get_session(&child_keep).await?.archived);
    assert!(
        h.store
            .get_session(&child_keep)
            .await?
            .is_some_and(|s| s.archived)
    );
    assert!(m.archive_locks.lock().await.is_empty());

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&h.dir).await;
    Ok(())
}

#[tokio::test]
async fn cascade_child_failure_continues_cleanup_returns_error_and_recovers_on_retry() -> TestResult
{
    let h = harness().await?;
    let (m, mut rx) = (&h.manager, h.manager.subscribe());
    let cwd = Some(h.dir.to_string_lossy().into_owned());

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child_fail = spawn_child(m, &parent.id, "落盘失败子", cwd.clone()).await?;
    let child_ok = spawn_child(m, &parent.id, "其余正常子", cwd.clone()).await?;
    let detached = spawn_child(m, &parent.id, "已独立子", cwd).await?;
    start_blocked(m, &mut rx, &detached).await?;
    m.detach_session(&detached).await?;

    start_blocked(m, &mut rx, &parent.id).await?;
    dispatch_collab_round(
        m,
        &h.store,
        &mut rx,
        (&parent.id, &child_fail),
        1,
        "block",
        false,
    )
    .await?;
    dispatch_collab_round(
        m,
        &h.store,
        &mut rx,
        (&parent.id, &child_ok),
        1,
        "block",
        false,
    )
    .await?;

    // 1) 归档时让 child_fail 触发真实 SQLite 编码落盘失败：
    //    不得伪报成功，但仍继续停机并归档 child_ok，且不碰已独立会话；故障未消前重试仍如实报错。
    let fail_live = m.live_for(&child_fail).await?;
    fail_live.inner.lock().await.session.context_used = Some(u64::MAX);

    assert!(matches!(
        m.archive_session(&parent.id, true).await,
        Err(SessionError::Storage(_))
    ));
    assert!(m.get_session(&parent.id).await?.archived);
    assert!(m.driver_of(&parent.id).await.is_none());
    let ok_after = m.get_session(&child_ok).await?;
    assert!(ok_after.archived && ok_after.status == SessionStatus::Idle);
    assert!(m.driver_of(&child_ok).await.is_none());
    assert!(m.driver_of(&child_fail).await.is_none());
    assert!(!m.get_session(&child_fail).await?.archived);
    assert!(
        h.store
            .get_session(&child_fail)
            .await?
            .is_some_and(|s| !s.archived)
    );
    let detached_after = m.get_session(&detached).await?;
    assert!(!detached_after.archived && detached_after.status == SessionStatus::WaitingApproval);
    assert!(matches!(
        m.archive_session(&parent.id, true).await,
        Err(SessionError::Storage(_))
    ));

    // 清除故障后重试归档：补齐失败子项并成功收敛。
    fail_live.inner.lock().await.session.context_used = None;
    drop(fail_live);
    let archived = m.archive_session(&parent.id, true).await?;
    assert!(archived.archived);
    assert!(m.get_session(&child_fail).await?.archived);
    assert!(
        h.store
            .get_session(&child_fail)
            .await?
            .is_some_and(|s| s.archived)
    );
    assert!(
        h.store
            .list_collab_turns(&parent.id, None, true)
            .await?
            .is_empty()
    );

    // 2) 恢复时让 child_fail 写盘失败：不得伪报成功，child_ok 仍被恢复，清除故障后重试补齐。
    let fail_live = m.live_for(&child_fail).await?;
    fail_live.inner.lock().await.session.context_used = Some(u64::MAX);
    assert!(matches!(
        m.archive_session(&parent.id, false).await,
        Err(SessionError::Storage(_))
    ));
    assert!(!m.get_session(&parent.id).await?.archived);
    assert!(!m.get_session(&child_ok).await?.archived);
    assert!(m.get_session(&child_fail).await?.archived);
    assert!(
        h.store
            .get_session(&child_fail)
            .await?
            .is_some_and(|s| s.archived)
    );

    fail_live.inner.lock().await.session.context_used = None;
    drop(fail_live);
    let restored = m.archive_session(&parent.id, false).await?;
    assert!(!restored.archived);
    assert!(!m.get_session(&child_fail).await?.archived);
    assert!(
        h.store
            .get_session(&child_fail)
            .await?
            .is_some_and(|s| !s.archived)
    );
    assert!(m.driver_of(&child_fail).await.is_none());
    assert!(m.driver_of(&child_ok).await.is_none());
    let detached_final = m.get_session(&detached).await?;
    assert!(!detached_final.archived && detached_final.status == SessionStatus::WaitingApproval);
    assert!(
        h.store
            .list_collab_turns(&parent.id, None, true)
            .await?
            .is_empty()
    );

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&h.dir).await;
    Ok(())
}
