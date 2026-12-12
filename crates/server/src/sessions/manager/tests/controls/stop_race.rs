//! `interrupt_session_all` 与最后子项自然完成重叠的确定性竞态回归测试。

use std::sync::Arc;
use std::sync::atomic::Ordering;

use mesh_protocol::{CollabTurnStatus, Event, SessionStatus};
use uuid::Uuid;

use super::super::extra::mock_params;
use super::stop_race_harness::{
    GateStore, race_harness, wait_notify, wait_parent_paused_and_unlocked,
};
use super::{TestResult, spawn_child, wait_done, wait_ev};
use crate::sessions::SessionError;
use crate::storage::Store;

#[tokio::test]
async fn stop_all_keeps_pause_and_readable_result_when_last_child_finishes_mid_stop() -> TestResult
{
    let h = race_harness().await?;
    let (m, mut rx) = (&h.manager, h.manager.subscribe());
    let cwd = Some(h.work_dir.to_string_lossy().into_owned());

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child = spawn_child(m, &parent.id, "最后子项", cwd).await?;

    let (cost_entered, cost_release) = GateStore::arm(&h.store.cost_gate, &child).await;
    let (done_entered, done_release) = GateStore::arm(&h.store.done_gate, &child).await;

    let tid = Uuid::new_v4();
    m.dispatch_child_turn(&parent.id, &child, tid, "race-child")
        .await?;
    wait_notify(&cost_entered, "子项进入收尾前门控").await?;
    // 此时父空闲、子仍为 Running（已确认存在运行中子项）。
    assert_eq!(m.get_session(&parent.id).await?.status, SessionStatus::Idle);
    assert_eq!(m.get_session(&child).await?.status, SessionStatus::Running);

    let m_bg = Arc::clone(m);
    let pid = parent.id.clone();
    let stop_task = tokio::spawn(async move { m_bg.interrupt_session_all(&pid).await });

    wait_parent_paused_and_unlocked(&h, &parent.id).await?;

    // 放行子项自然完成至 Done 落盘（仍持子 action 锁，停止全部尚未检查到子项）。
    cost_release.notify_one();
    wait_notify(&done_entered, "子项协作轮次落盘 Done").await?;

    // 模拟子项完成后尝试自动续跑：必须被暂停拦截，不误唤醒父会话。
    let blocked = m
        .try_collab_continue(&parent.id, |items| format!("merge:{}", items.len()))
        .await?;
    assert!(blocked.is_empty());

    // 放行子项收尾释放子锁，停止全部看到子已空闲并结束。
    done_release.notify_one();
    wait_done(&mut rx, &child, false).await?;
    stop_task.await??;

    // 明确发生过停止：保持暂停不回滚、返回 Ok、后续续跑仍被拦截，结果完整可查。
    assert!(h.store.is_auto_continue_paused(&parent.id).await?);
    assert_eq!(m.get_session(&parent.id).await?.status, SessionStatus::Idle);
    let still_blocked = m
        .try_collab_continue(&parent.id, |items| format!("late:{}", items.len()))
        .await?;
    assert!(still_blocked.is_empty());

    let output = m
        .read_collab_turn(&parent.id, &child, Some(&tid.to_string()), None)
        .await?;
    assert_eq!(output.turn.status, CollabTurnStatus::Done);
    assert!(output.turn.handled_at.is_none());
    assert!(output.text.contains("子项已完成结果"));
    let children = m.list_collab_children(&parent.id).await?;
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].turns.len(), 1);
    assert_eq!(children[0].turns[0].status, CollabTurnStatus::Done);
    let events = m
        .list_collab_turn_events(&parent.id, &child, &tid.to_string(), None, 50)
        .await?;
    assert!(!events.is_empty());

    // 用户主动继续后解除暂停，未处理结果可正常被承接而不悬空。
    m.send_message(&parent.id, "用户继续", Vec::new(), false)
        .await?;
    wait_done(&mut rx, &parent.id, false).await?;
    assert!(!h.store.is_auto_continue_paused(&parent.id).await?);
    let consumed = m
        .try_collab_continue(&parent.id, |items| format!("resumed:{}", items.len()))
        .await?;
    assert_eq!(consumed.len(), 1);
    assert_eq!(consumed[0].turn_id, tid.to_string());
    wait_done(&mut rx, &parent.id, false).await?;

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&h.root).await;
    Ok(())
}

#[tokio::test]
async fn stop_all_natural_finish_preserves_later_user_resume_and_stop() -> TestResult {
    let h = race_harness().await?;
    let (m, mut rx) = (&h.manager, h.manager.subscribe());
    let cwd = Some(h.work_dir.to_string_lossy().into_owned());

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child = spawn_child(m, &parent.id, "子项", cwd).await?;

    // 场景 A：停止全部置暂停后、最后子项自然完成前，用户主动发消息恢复 -> 恢复不被旧停止覆盖。
    let (cost_entered, cost_release) = GateStore::arm(&h.store.cost_gate, &child).await;
    m.dispatch_child_turn(&parent.id, &child, Uuid::new_v4(), "race-child")
        .await?;
    wait_notify(&cost_entered, "场景A子项门控").await?;

    let m_bg = Arc::clone(m);
    let pid = parent.id.clone();
    let stop_task = tokio::spawn(async move { m_bg.interrupt_session_all(&pid).await });
    wait_parent_paused_and_unlocked(&h, &parent.id).await?;

    m.send_message(&parent.id, "user-resume", Vec::new(), false)
        .await?;
    wait_done(&mut rx, &parent.id, false).await?;
    assert!(!h.store.is_auto_continue_paused(&parent.id).await?);

    cost_release.notify_one();
    wait_done(&mut rx, &child, false).await?;
    stop_task.await??;
    assert!(!h.store.is_auto_continue_paused(&parent.id).await?);

    // 场景 B：停止全部置暂停后，用户先恢复再发起单会话停止，最后子项自然完成 -> 后来的停止不被覆盖。
    let (cost_entered, cost_release) = GateStore::arm(&h.store.cost_gate, &child).await;
    m.dispatch_child_turn(&parent.id, &child, Uuid::new_v4(), "race-child")
        .await?;
    wait_notify(&cost_entered, "场景B子项门控").await?;

    let m_bg = Arc::clone(m);
    let pid = parent.id.clone();
    let stop_task = tokio::spawn(async move { m_bg.interrupt_session_all(&pid).await });
    wait_parent_paused_and_unlocked(&h, &parent.id).await?;

    m.send_message(&parent.id, "block", Vec::new(), false)
        .await?;
    wait_ev(&mut rx, &parent.id, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;
    assert!(!h.store.is_auto_continue_paused(&parent.id).await?);
    m.interrupt_session(&parent.id).await?;
    wait_done(&mut rx, &parent.id, true).await?;
    assert!(h.store.is_auto_continue_paused(&parent.id).await?);

    cost_release.notify_one();
    wait_done(&mut rx, &child, false).await?;
    stop_task.await??;
    assert!(h.store.is_auto_continue_paused(&parent.id).await?);
    assert!(
        m.try_collab_continue(&parent.id, |items| format!("blocked:{}", items.len()))
            .await?
            .is_empty()
    );

    // 场景 C：停止全部置暂停后，用户通过提升排队消息恢复，最后子项自然完成 -> 恢复同样不被覆盖。
    m.send_message(&parent.id, "block", Vec::new(), false)
        .await?;
    wait_ev(&mut rx, &parent.id, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;
    let (queued, qid) = m
        .send_message(&parent.id, "promoted-resume", Vec::new(), false)
        .await?;
    assert!(queued);
    let qid = qid.ok_or("缺少排队消息 ID")?;
    m.interrupt_session(&parent.id).await?;
    wait_done(&mut rx, &parent.id, true).await?;
    h.store.set_auto_continue_paused(&parent.id, false).await?;

    let (cost_entered, cost_release) = GateStore::arm(&h.store.cost_gate, &child).await;
    m.dispatch_child_turn(&parent.id, &child, Uuid::new_v4(), "race-child")
        .await?;
    wait_notify(&cost_entered, "场景C子项门控").await?;

    let m_bg = Arc::clone(m);
    let pid = parent.id.clone();
    let stop_task = tokio::spawn(async move { m_bg.interrupt_session_all(&pid).await });
    wait_parent_paused_and_unlocked(&h, &parent.id).await?;

    m.promote_queued_message(&parent.id, &qid).await?;
    wait_done(&mut rx, &parent.id, false).await?;
    assert!(!h.store.is_auto_continue_paused(&parent.id).await?);

    cost_release.notify_one();
    wait_done(&mut rx, &child, false).await?;
    stop_task.await??;
    assert!(!h.store.is_auto_continue_paused(&parent.id).await?);

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&h.root).await;
    Ok(())
}

#[tokio::test]
async fn stop_all_idle_with_unhandled_result_and_parent_interrupt_failure() -> TestResult {
    let h = race_harness().await?;
    let (m, mut rx) = (&h.manager, h.manager.subscribe());
    let cwd = Some(h.work_dir.to_string_lossy().into_owned());

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child = spawn_child(m, &parent.id, "空闲子项", cwd.clone()).await?;
    let detached = spawn_child(m, &parent.id, "脱离忙碌子项", cwd).await?;
    m.detach_session(&detached).await?;

    // 制造一条已完成未处理的协作结果，并让脱离会话保持忙碌。
    m.dispatch_child_turn(&parent.id, &child, Uuid::new_v4(), "race-child")
        .await?;
    wait_done(&mut rx, &child, false).await?;
    m.send_message(&detached, "block", Vec::new(), false)
        .await?;
    wait_ev(&mut rx, &detached, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;

    // 父与直属子均空闲时：返回 Idle、不触碰暂停标记、不误停脱离会话。
    assert!(matches!(
        m.interrupt_session_all(&parent.id).await,
        Err(SessionError::Idle)
    ));
    assert!(!h.store.is_auto_continue_paused(&parent.id).await?);
    assert_eq!(
        m.get_session(&detached).await?.status,
        SessionStatus::WaitingApproval
    );

    // 父忙碌、无忙碌子且父驱动打断失败：原未暂停时原子回滚；原已暂停时保留暂停。
    m.send_message(&parent.id, "block", Vec::new(), false)
        .await?;
    wait_ev(&mut rx, &parent.id, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;
    h.fail_interrupt.store(true, Ordering::SeqCst);
    assert!(matches!(
        m.interrupt_session_all(&parent.id).await,
        Err(SessionError::Provider(_))
    ));
    assert!(!h.store.is_auto_continue_paused(&parent.id).await?);
    assert_eq!(
        m.get_session(&parent.id).await?.status,
        SessionStatus::WaitingApproval
    );

    h.store.set_auto_continue_paused(&parent.id, true).await?;
    assert!(matches!(
        m.interrupt_session_all(&parent.id).await,
        Err(SessionError::Provider(_))
    ));
    assert!(h.store.is_auto_continue_paused(&parent.id).await?);

    h.fail_interrupt.store(false, Ordering::SeqCst);
    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&h.root).await;
    Ok(())
}
