//! 双端并发归档/恢复顺序性与级联子项失败重试回归测试（事件驱动门控、无固定等待）。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{Event, SessionStatus};

use super::super::extra::mock_params;
use super::{TestResult, dispatch_collab_round, harness, spawn_child, start_blocked, wait_ev};
use crate::sessions::{SessionError, SessionManager};

/// 等待同一主会话的并发归档/恢复调用拿到同一把按会话串行锁并进入排队。
async fn wait_archive_waiter(m: &SessionManager, session_id: &str) -> TestResult {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let queued = m
                .archive_locks
                .get_existing(session_id)
                .is_some_and(|lock| Arc::strong_count(&lock) >= 3);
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
    let m = Arc::clone(&h.manager);
    let mut rx = m.subscribe();
    let cwd = h.cwd();

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let other_parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child_keep = spawn_child(&m, &parent.id, "协作 A", cwd).await?;

    start_blocked(&m, &mut rx, &parent.id).await?;
    dispatch_collab_round(&m, &mut rx, (&parent.id, &child_keep), "block", false).await?;

    // 1) 归档先启动、恢复随后到达：在级联停子前挂住 child_keep.action，验证：
    //    - 无全局串行：无关主会话 other_parent 可立即完成归档；
    //    - 双端顺序一致：并发恢复排队等待归档完整收尾后再恢复主和直属子，绝不交错。
    let keep_live = m.live_for(&child_keep).await?;
    let keep_gate = keep_live.action.lock().await;

    let archive_task = tokio::spawn({
        let (m, pid) = (Arc::clone(&m), parent.id.clone());
        async move { m.archive_session(&pid, true).await }
    });
    wait_archived_state(&mut rx, &parent.id, true).await?;

    assert!(m.archive_session(&other_parent.id, true).await?.archived);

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
    assert!(m.archive_locks.get_existing(&parent.id).is_none());
    assert!(m.archive_locks.get_existing(&other_parent.id).is_none());

    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn cascade_child_failure_continues_cleanup_returns_error_and_recovers_on_retry() -> TestResult
{
    let h = harness().await?;
    let (m, mut rx) = (&h.manager, h.manager.subscribe());
    let cwd = h.cwd();

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child_fail = spawn_child(m, &parent.id, "落盘失败子", cwd.clone()).await?;
    let child_ok = spawn_child(m, &parent.id, "其余正常子", cwd.clone()).await?;
    let other = m.create_session(mock_params(cwd, None, None)).await?;
    start_blocked(m, &mut rx, &other.id).await?;

    start_blocked(m, &mut rx, &parent.id).await?;
    dispatch_collab_round(m, &mut rx, (&parent.id, &child_fail), "block", false).await?;
    dispatch_collab_round(m, &mut rx, (&parent.id, &child_ok), "block", false).await?;

    // 1) 归档时让 child_fail 触发真实 SQLite 编码落盘失败：
    //    不得伪报成功，但仍继续停机并归档 child_ok，且不碰已独立会话；故障未消前重试仍如实报错，
    //    且 child_fail 的内存队列/待决审批/当前回合在 DB 提交失败时不被提前丢弃。
    let fail_live = m.live_for(&child_fail).await?;
    m.send_message(&child_fail, "待保留排队消息", Vec::new(), false)
        .await?;
    assert_eq!(fail_live.inner.lock().await.queue.len(), 1);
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
    // V50-354：DB 提交失败不得提前强杀运行中驱动，避免造成 archived=false / status=Running / driver=None 永久卡死。
    assert!(m.driver_of(&child_fail).await.is_some());
    assert!(!m.get_session(&child_fail).await?.archived);
    {
        let st = fail_live.inner.lock().await;
        assert_eq!(st.queue.len(), 1, "DB 失败不得提前清空用户队列");
        assert!(st.current_turn.is_some(), "DB 失败不得提前清空当前回合");
        assert!(!st.pending.is_empty(), "DB 失败不得提前清空待决审批");
    }
    assert!(
        h.store
            .get_session(&child_fail)
            .await?
            .is_some_and(|s| !s.archived)
    );
    let other_after = m.get_session(&other.id).await?;
    assert!(!other_after.archived && other_after.status == SessionStatus::WaitingApproval);
    assert!(matches!(
        m.archive_session(&parent.id, true).await,
        Err(SessionError::Storage(_))
    ));

    // 清除故障后重试归档：补齐失败子项并单事务落盘 SessionUpdated + TurnFinished + QueueUpdated。
    fail_live.inner.lock().await.session.context_used = None;
    drop(fail_live);
    let seq_before_retry = h.store.latest_seq().await?;
    let archived = m.archive_session(&parent.id, true).await?;
    assert!(archived.archived);
    assert!(m.get_session(&child_fail).await?.archived);
    let retry_events = h
        .store
        .list_session_events_range(&child_fail, Some(seq_before_retry + 1), None, 20)
        .await?;
    assert!(
        retry_events
            .iter()
            .any(|e| matches!(&e.event, Event::SessionUpdated { session } if session.archived))
    );
    assert!(retry_events.iter().any(|e| matches!(
        &e.event,
        Event::TurnFinished {
            interrupted: true,
            ..
        }
    )));
    assert!(
        retry_events
            .iter()
            .any(|e| matches!(&e.event, Event::QueueUpdated { queue, .. } if queue.is_empty()))
    );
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
    let other_final = m.get_session(&other.id).await?;
    assert!(!other_final.archived && other_final.status == SessionStatus::WaitingApproval);
    assert!(
        h.store
            .list_collab_turns(&parent.id, None, true)
            .await?
            .is_empty()
    );

    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn child_creation_is_capped_per_parent_without_affecting_other_parents() -> TestResult {
    let h = harness().await?;
    let m = &h.manager;
    let cwd = h.cwd();
    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let other = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;

    for idx in 0..64 {
        spawn_child(m, &parent.id, &format!("子{idx}"), cwd.clone()).await?;
    }
    let err = spawn_child(m, &parent.id, "超限子", cwd.clone())
        .await
        .err()
        .ok_or("第 65 个活跃子会话应被拒绝")?;
    assert!(
        err.to_string().contains("上限"),
        "错误应明确提示上限: {err}"
    );
    assert_eq!(
        h.store.list_child_sessions(&parent.id, false).await?.len(),
        64
    );

    // 上限按父会话独立计数。
    spawn_child(m, &other.id, "他父首子", cwd).await?;

    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn child_creation_racing_parent_archive_never_leaves_active_orphan() -> TestResult {
    let h = harness().await?;
    let m = &h.manager;
    let cwd = h.cwd();
    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;

    let (created, archived) = tokio::join!(
        spawn_child(m, &parent.id, "竞态子", cwd.clone()),
        m.archive_session(&parent.id, true)
    );
    archived?;
    // 无论谁先拿到父 `action` 锁：要么创建被拒（父已归档），要么子会话已被级联归档。
    if let Err(err) = created {
        assert!(
            err.to_string().contains("归档"),
            "拒绝原因应为父已归档: {err}"
        );
    }
    assert!(
        h.store
            .list_child_sessions(&parent.id, false)
            .await?
            .is_empty(),
        "已归档父会话下不得残留未归档子会话"
    );
    // 父已归档后再创建必须明确拒绝。
    assert!(matches!(
        spawn_child(m, &parent.id, "归档后子", cwd).await,
        Err(err) if err.to_string().contains("归档")
    ));

    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn archive_owned_child_closes_only_that_child_and_is_idempotent() -> TestResult {
    let h = harness().await?;
    let (m, mut rx) = (&h.manager, h.manager.subscribe());
    let cwd = h.cwd();
    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let other = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child = spawn_child(m, &parent.id, "孤儿子", cwd.clone()).await?;
    let sibling = spawn_child(m, &parent.id, "兄弟子", cwd).await?;
    dispatch_collab_round(m, &mut rx, (&parent.id, &child), "block", false).await?;

    // 非本父会话名下的子会话拒绝归档，且不改变其状态。
    assert!(matches!(
        m.archive_owned_child(&other.id, &child).await,
        Err(SessionError::InvalidInput(_))
    ));
    assert!(!m.get_session(&child).await?.archived);

    m.archive_owned_child(&parent.id, &child).await?;
    assert!(m.get_session(&child).await?.archived);
    assert!(m.driver_of(&child).await.is_none());
    assert!(!m.get_session(&parent.id).await?.archived);
    assert!(!m.get_session(&sibling).await?.archived);
    let turns = h
        .store
        .list_collab_turns(&parent.id, Some(&child), false)
        .await?;
    assert_eq!(turns.len(), 1);
    assert_eq!(
        turns[0].status,
        mesh_protocol::CollabTurnStatus::Interrupted
    );
    assert!(turns[0].handled_at.is_some());

    // 幂等：已归档再次归档视为成功。
    m.archive_owned_child(&parent.id, &child).await?;

    // 半失败重试：即使子会话已落盘为 archived=true，仍须闭合遗留的 Running 协作轮次。
    let half_child = spawn_child(m, &parent.id, "半失败重试子", h.cwd()).await?;
    dispatch_collab_round(m, &mut rx, (&parent.id, &half_child), "block", false).await?;
    let mut archived_half = m.get_session(&half_child).await?;
    archived_half.archived = true;
    h.store.save_session(&archived_half).await?;
    m.live_for(&half_child)
        .await?
        .inner
        .lock()
        .await
        .session
        .archived = true;
    m.archive_owned_child(&parent.id, &half_child).await?;
    let half_turns = h
        .store
        .list_collab_turns(&parent.id, Some(&half_child), false)
        .await?;
    assert_eq!(half_turns.len(), 1);
    assert_eq!(
        half_turns[0].status,
        mesh_protocol::CollabTurnStatus::Interrupted
    );
    assert!(half_turns[0].handled_at.is_some());

    m.shutdown_all().await;
    Ok(())
}
