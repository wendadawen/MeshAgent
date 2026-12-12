//! `interrupt_session_all` 与最后子项自然完成重叠的确定性竞态回归测试（复用真实内存 SQLite 与现有夹具）。

use std::collections::BTreeMap;

use mesh_protocol::{CollabTurnStatus, Event, ProviderKind, SessionStatus};
use uuid::Uuid;

use super::super::extra::mock_params;
use super::{TestResult, question_manager, spawn_child, wait_done, wait_ev};
use crate::sessions::{PendingCollabTurn, SessionError};
use crate::storage::{SqliteStore, Store};

async fn grant_mock_delegation(store: &SqliteStore) -> TestResult {
    let delegated = BTreeMap::from([(ProviderKind::Mock, vec!["fake-model".to_owned()])]);
    store
        .set_meta("delegated_models", &serde_json::to_string(&delegated)?)
        .await?;
    Ok(())
}

fn format_continue_prompt(tag: &str, items: &[PendingCollabTurn]) -> String {
    let ids: Vec<&str> = items.iter().map(|i| i.turn.turn_id.as_str()).collect();
    format!("{tag}:{} turns={}", items.len(), ids.join(","))
}

async fn start_dispatched_ask(
    m: &crate::sessions::SessionManager,
    rx: &mut tokio::sync::broadcast::Receiver<mesh_protocol::EventEnvelope>,
    parent_id: &str,
    child_id: &str,
) -> TestResult<Uuid> {
    let tid = Uuid::new_v4();
    m.dispatch_collab_turn(parent_id, child_id, tid, "ask")
        .await?;
    wait_ev(rx, child_id, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;
    Ok(tid)
}

#[tokio::test]
async fn stop_all_keeps_pause_and_readable_result_when_last_child_finishes_mid_stop() -> TestResult
{
    let (m, store, root, work_dir) = question_manager(None).await?;
    grant_mock_delegation(&store).await?;
    let mut rx = m.subscribe();
    let cwd = Some(work_dir.to_string_lossy().into_owned());

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child = spawn_child(&m, &parent.id, "最后子项", cwd).await?;
    let tid = start_dispatched_ask(&m, &mut rx, &parent.id, &child).await?;
    assert_eq!(m.get_session(&parent.id).await?.status, SessionStatus::Idle);
    assert_eq!(
        m.get_session(&child).await?.status,
        SessionStatus::WaitingApproval
    );

    // 阶段一：父锁内已确认存在运行中子项并确立暂停，随后释放父锁。
    let prepared = m.prepare_interrupt_all(&parent.id).await?;
    assert!(store.is_auto_continue_paused(&parent.id).await?);

    // 阶段一与阶段二之间：最后子项先自然完成，且尝试自动续跑被暂停拦截。
    m.respond_question(&child, "q-1", "子项已完成结果").await?;
    wait_done(&mut rx, &child, false).await?;
    let blocked = m
        .try_collab_continue(&parent.id, |items| format_continue_prompt("merge", items))
        .await?;
    assert!(blocked.is_empty());

    // 阶段二：遍历子项发现均已空闲，仍返回 Ok 并保持暂停、不回滚、不误唤醒，结果完整可查。
    m.finish_interrupt_all(&parent.id, prepared).await?;
    assert!(store.is_auto_continue_paused(&parent.id).await?);
    assert_eq!(m.get_session(&parent.id).await?.status, SessionStatus::Idle);
    assert!(
        m.try_collab_continue(&parent.id, |items| format_continue_prompt("late", items))
            .await?
            .is_empty()
    );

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
    assert!(!store.is_auto_continue_paused(&parent.id).await?);
    let consumed = m
        .try_collab_continue(&parent.id, |items| format_continue_prompt("resumed", items))
        .await?;
    assert_eq!(consumed.len(), 1);
    assert_eq!(consumed[0].turn_id, tid.to_string());
    wait_done(&mut rx, &parent.id, false).await?;
    assert!(
        m.try_collab_continue(&parent.id, |items| format_continue_prompt("again", items))
            .await?
            .is_empty()
    );

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn stop_all_natural_finish_preserves_later_user_resume_and_stop() -> TestResult {
    let (m, store, root, work_dir) = question_manager(None).await?;
    grant_mock_delegation(&store).await?;
    let mut rx = m.subscribe();
    let cwd = Some(work_dir.to_string_lossy().into_owned());

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child = spawn_child(&m, &parent.id, "子项", cwd).await?;

    // 场景 A：阶段一置暂停后，用户发消息恢复且最后子项自然完成 -> 阶段二不覆盖恢复。
    start_dispatched_ask(&m, &mut rx, &parent.id, &child).await?;
    let prepared = m.prepare_interrupt_all(&parent.id).await?;
    m.send_message(&parent.id, "user-resume", Vec::new(), false)
        .await?;
    wait_done(&mut rx, &parent.id, false).await?;
    assert!(!store.is_auto_continue_paused(&parent.id).await?);

    m.respond_question(&child, "q-1", "done-a").await?;
    wait_done(&mut rx, &child, false).await?;
    m.finish_interrupt_all(&parent.id, prepared).await?;
    assert!(!store.is_auto_continue_paused(&parent.id).await?);

    // 场景 B：阶段一置暂停后，用户先恢复再发起单会话停止，最后子项自然完成 -> 阶段二不覆盖后来的停止。
    start_dispatched_ask(&m, &mut rx, &parent.id, &child).await?;
    let prepared = m.prepare_interrupt_all(&parent.id).await?;
    m.send_message(&parent.id, "ask", Vec::new(), false).await?;
    wait_ev(&mut rx, &parent.id, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;
    assert!(!store.is_auto_continue_paused(&parent.id).await?);
    m.interrupt_session(&parent.id).await?;
    wait_done(&mut rx, &parent.id, true).await?;
    assert!(store.is_auto_continue_paused(&parent.id).await?);

    m.respond_question(&child, "q-1", "done-b").await?;
    wait_done(&mut rx, &child, false).await?;
    m.finish_interrupt_all(&parent.id, prepared).await?;
    assert!(store.is_auto_continue_paused(&parent.id).await?);
    assert!(
        m.try_collab_continue(&parent.id, |items| {
            format_continue_prompt("blocked", items)
        })
        .await?
        .is_empty()
    );

    // 场景 C：阶段一置暂停后，用户通过提升排队消息恢复且最后子项自然完成 -> 阶段二不覆盖恢复。
    m.send_message(&parent.id, "ask", Vec::new(), false).await?;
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
    store.set_auto_continue_paused(&parent.id, false).await?;

    start_dispatched_ask(&m, &mut rx, &parent.id, &child).await?;
    let prepared = m.prepare_interrupt_all(&parent.id).await?;
    m.promote_queued_message(&parent.id, &qid).await?;
    wait_done(&mut rx, &parent.id, false).await?;
    assert!(!store.is_auto_continue_paused(&parent.id).await?);

    m.respond_question(&child, "q-1", "done-c").await?;
    wait_done(&mut rx, &child, false).await?;
    m.finish_interrupt_all(&parent.id, prepared).await?;
    assert!(!store.is_auto_continue_paused(&parent.id).await?);

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn stop_all_idle_with_unhandled_result_and_parent_interrupt_failure() -> TestResult {
    let (m, store, root, work_dir) = question_manager(None).await?;
    grant_mock_delegation(&store).await?;
    let mut rx = m.subscribe();
    let cwd = Some(work_dir.to_string_lossy().into_owned());

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child = spawn_child(&m, &parent.id, "空闲子项", cwd.clone()).await?;
    let detached = spawn_child(&m, &parent.id, "脱离忙碌子项", cwd).await?;
    m.detach_session(&detached).await?;

    // 制造一条已完成未处理的协作结果，并让脱离会话保持忙碌。
    m.dispatch_collab_turn(&parent.id, &child, Uuid::new_v4(), "done-before-stop")
        .await?;
    wait_done(&mut rx, &child, false).await?;
    m.send_message(&detached, "ask", Vec::new(), false).await?;
    wait_ev(&mut rx, &detached, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;

    // 父与直属子均空闲时：返回 Idle、不触碰暂停标记、不误停脱离会话。
    assert!(matches!(
        m.interrupt_session_all(&parent.id).await,
        Err(SessionError::Idle)
    ));
    assert!(!store.is_auto_continue_paused(&parent.id).await?);
    assert_eq!(
        m.get_session(&detached).await?.status,
        SessionStatus::WaitingApproval
    );

    // 父忙碌、无忙碌子且父驱动不可用导致打断失败：原未暂停时父锁内回滚；原已暂停时保留暂停。
    m.send_message(&parent.id, "ask", Vec::new(), false).await?;
    wait_ev(&mut rx, &parent.id, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;
    let parent_live = m
        .lives
        .lock()
        .await
        .get(&parent.id)
        .cloned()
        .ok_or("缺少父会话 live")?;
    let saved_driver = parent_live.inner.lock().await.driver.take();
    assert!(matches!(
        m.interrupt_session_all(&parent.id).await,
        Err(SessionError::Provider(_))
    ));
    assert!(!store.is_auto_continue_paused(&parent.id).await?);
    assert_eq!(
        m.get_session(&parent.id).await?.status,
        SessionStatus::WaitingApproval
    );

    store.set_auto_continue_paused(&parent.id, true).await?;
    assert!(matches!(
        m.interrupt_session_all(&parent.id).await,
        Err(SessionError::Provider(_))
    ));
    assert!(store.is_auto_continue_paused(&parent.id).await?);
    parent_live.inner.lock().await.driver = saved_driver;

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}
