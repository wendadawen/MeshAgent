//! 会话管理器单元测试（续）：审批中断、上下文压缩、归档休眠与旧版历史边界。

use super::*;
use crate::workspace::LocalGitOps;

pub(super) fn mock_params(
    cwd: Option<String>,
    title: Option<String>,
    permission: Option<PermissionMode>,
) -> CreateParams {
    CreateParams {
        provider: ProviderKind::Mock,
        model: None,
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        cwd,
        title,
        permission,
        roster: None,
    }
}

#[tokio::test]
async fn approval_and_interrupt_hold_queue() -> Result<(), String> {
    let Harness {
        manager,
        log,
        interrupts,
        approvals,
        dir,
        ..
    } = harness().await?;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(mock_params(
            Some(dir.to_string_lossy().into_owned()),
            None,
            None,
        ))
        .await
        .map_err(|err| err.to_string())?;
    manager
        .send_message(&session.id, "block", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::ApprovalRequested { .. })
    })
    .await?;
    let (queued, queue_id) = manager
        .send_message(&session.id, "later", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    assert!(queued);
    assert!(queue_id.is_some());
    manager
        .interrupt_session(&session.id)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(
            event,
            Event::TurnFinished {
                ok: false,
                interrupted: true,
                ..
            }
        )
    })
    .await?;
    let detail = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(detail.queue.len(), 1);
    assert_eq!(detail.session.status, SessionStatus::Idle);
    assert!(detail.pending_approvals.is_empty());
    assert_eq!(interrupts.load(Ordering::SeqCst), 1);
    assert_eq!(log.lock().await.clone(), vec!["block".to_owned()]);
    let queued_id = detail.queue[0].id.clone();
    manager
        .cancel_queued_message(&session.id, &queued_id)
        .await
        .map_err(|err| err.to_string())?;

    manager
        .send_message(&session.id, "block", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::ApprovalRequested { .. })
    })
    .await?;
    let pending = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(pending.session.status, SessionStatus::WaitingApproval);
    assert_eq!(pending.pending_approvals.len(), 1);
    manager
        .respond_approval(&session.id, "ap-1", ApprovalDecision::Allow)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let done = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(done.session.status, SessionStatus::Idle);
    assert!(done.pending_approvals.is_empty());
    let decisions = approvals.lock().await.clone();
    assert_eq!(decisions, vec![("ap-1".into(), ApprovalDecision::Allow)]);
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn compact_runs_lifecycle_and_rejects_busy() -> Result<(), String> {
    let Harness { manager, dir, .. } = harness().await?;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(mock_params(
            Some(dir.to_string_lossy().into_owned()),
            None,
            None,
        ))
        .await
        .map_err(|err| err.to_string())?;
    manager
        .compact_session(&session.id)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let detail = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(detail.session.status, SessionStatus::Idle);
    assert_eq!(detail.session.context_used, Some(32));

    manager
        .send_message(&session.id, "block", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::ApprovalRequested { .. })
    })
    .await?;
    assert!(manager.compact_session(&session.id).await.is_err());

    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn archive_and_idle_reap_release_idle_drivers_but_keep_busy() -> Result<(), String> {
    let Harness {
        manager, dir, log, ..
    } = harness().await?;
    let mut rx = manager.subscribe();
    let cwd = Some(dir.to_string_lossy().into_owned());
    let idle_s = manager
        .create_session(mock_params(cwd.clone(), None, None))
        .await
        .map_err(|err| err.to_string())?;
    let busy_s = manager
        .create_session(mock_params(cwd, None, None))
        .await
        .map_err(|err| err.to_string())?;

    manager
        .send_message(&idle_s.id, "hello", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    manager
        .send_message(&busy_s.id, "block", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::ApprovalRequested { .. })
    })
    .await?;

    let reaped = manager.reap_idle_drivers(Duration::ZERO).await;
    assert_eq!(reaped, 1);
    assert!(manager.driver_of(&idle_s.id).await.is_none());
    assert!(manager.driver_of(&busy_s.id).await.is_some());

    manager
        .send_message(&idle_s.id, "again", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert!(manager.driver_of(&idle_s.id).await.is_some());

    manager
        .archive_session(&idle_s.id, true, &LocalGitOps::new())
        .await
        .map_err(|err| err.to_string())?;
    assert!(manager.driver_of(&idle_s.id).await.is_none());
    assert_eq!(log.lock().await.as_slice(), ["hello", "block", "again"]);

    manager.shutdown_all().await;
    assert!(manager.driver_of(&busy_s.id).await.is_none());

    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn sleep_preserves_thread_and_history_and_rejects_busy() -> Result<(), String> {
    let Harness { manager, dir, .. } = harness().await?;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(mock_params(None, None, None))
        .await
        .map_err(|e| e.to_string())?;
    manager
        .send_message(&session.id, "first", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let before = manager
        .get_session(&session.id)
        .await
        .map_err(|e| e.to_string())?;
    assert!(before.external_id.is_some());
    let slept = manager
        .sleep_session(&session.id)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(slept.external_id, before.external_id);
    assert_eq!(slept.context_used, before.context_used);
    assert!(manager.driver_of(&session.id).await.is_none());
    let after = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|e| e.to_string())?;
    assert!(
        after
            .events
            .iter()
            .any(|env| matches!(&env.event,Event::UserMessage{text,..} if text=="first"))
    );
    assert!(
        !after
            .events
            .iter()
            .any(|env| matches!(env.event, Event::SessionCleared))
    );
    manager
        .send_message(&session.id, "block", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| matches!(e, Event::ApprovalRequested { .. })).await?;
    assert!(manager.sleep_session(&session.id).await.is_err());
    assert!(manager.driver_of(&session.id).await.is_some());
    manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn get_session_detail_paginates_on_turn_boundaries() -> Result<(), String> {
    let Harness { manager, dir, .. } = harness().await?;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(mock_params(
            Some(dir.to_string_lossy().into_owned()),
            Some("分页测试".into()),
            Some(PermissionMode::Auto),
        ))
        .await
        .map_err(|err| err.to_string())?;

    for prompt in ["第一轮", "第二轮", "第三轮"] {
        manager
            .send_message(&session.id, prompt, Vec::new(), false)
            .await
            .map_err(|err| err.to_string())?;
        wait_event(&mut rx, |event| matches!(event, Event::TurnFinished { .. })).await?;
    }

    let full = manager
        .get_session_detail(&session.id, None, Some(200))
        .await
        .map_err(|err| err.to_string())?;
    assert!(!full.has_more);
    assert!(full.events.len() >= 9);

    let latest = manager
        .get_session_detail(&session.id, None, Some(5))
        .await
        .map_err(|err| err.to_string())?;
    assert!(latest.has_more);
    assert!(matches!(
        latest.events.first().map(|e| &e.event),
        Some(Event::UserMessage { .. } | Event::TurnStarted { .. })
    ));

    let mut collected = latest.events.clone();
    let mut cursor = latest.events.first().map(|e| e.seq);
    let mut has_more = latest.has_more;
    while has_more {
        let page = manager
            .get_session_detail(&session.id, cursor, Some(5))
            .await
            .map_err(|err| err.to_string())?;
        assert!(!page.events.is_empty());
        let mut next = page.events;
        next.extend(collected);
        collected = next;
        cursor = collected.first().map(|e| e.seq);
        has_more = page.has_more;
    }
    let collected_seqs: Vec<u64> = collected.iter().map(|e| e.seq).collect();
    let full_seqs: Vec<u64> = full.events.iter().map(|e| e.seq).collect();
    assert_eq!(collected_seqs, full_seqs);

    manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn switch_agent_is_idempotent_and_preserves_handoff_across_failed_first_turn()
-> Result<(), String> {
    let Harness {
        manager, log, dir, ..
    } = harness().await?;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(mock_params(
            Some(dir.to_string_lossy().into_owned()),
            Some("切号回滚测试".into()),
            Some(PermissionMode::Auto),
        ))
        .await
        .map_err(|err| err.to_string())?;

    manager
        .send_message(&session.id, "原始需求：请实现交接保护", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| matches!(event, Event::TurnFinished { .. })).await?;

    // 切到不同模型：写入一次 AgentSwitched
    let params = crate::sessions::SwitchAgentParams {
        session_id: session.id.clone(),
        provider: ProviderKind::Mock,
        model: Some("mock-fast".into()),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
    };
    manager
        .switch_session_agent(params)
        .await
        .map_err(|err| err.to_string())?;
    // 重复切到完全相同的目标：幂等短路，不再追加第二次 AgentSwitched
    manager
        .switch_session_agent(crate::sessions::SwitchAgentParams {
            session_id: session.id.clone(),
            provider: ProviderKind::Mock,
            model: Some("mock-fast".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
        })
        .await
        .map_err(|err| err.to_string())?;

    let detail = manager
        .get_session_detail(&session.id, None, Some(100))
        .await
        .map_err(|err| err.to_string())?;
    let switch_count = detail
        .events
        .iter()
        .filter(|e| matches!(e.event, Event::AgentSwitched { .. }))
        .count();
    assert_eq!(switch_count, 1);

    // 切换后的首轮执行失败：即使驱动已回传 external_id，交接上下文仍必须回滚保留
    manager
        .send_message(&session.id, "[FAIL] 首轮异常", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::TurnFinished { ok: false, .. })
    })
    .await?;

    // 重试发送：必须仍然携带 [会话交接上下文] 与「原始需求」
    manager
        .send_message(&session.id, "重试继续", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 交接成功后的下一轮：不再重复附带交接上下文
    manager
        .send_message(&session.id, "后续正常对话", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    let sent = log.lock().await.clone();
    assert!(sent.len() >= 4);
    assert!(sent[2].contains("[会话交接上下文]"));
    assert!(sent[2].contains("原始需求：请实现交接保护"));
    assert!(!sent[3].contains("[会话交接上下文]"));

    manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn pin_session_syncs_without_bumping_updated_at_and_clears_on_archive() -> Result<(), String>
{
    let Harness { manager, dir, .. } = harness().await?;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(mock_params(
            Some(dir.to_string_lossy().into_owned()),
            Some("置顶测试".into()),
            Some(PermissionMode::Auto),
        ))
        .await
        .map_err(|err| err.to_string())?;
    let initial_updated_at = session.updated_at;

    let pinned = manager
        .pin_session(&session.id, true)
        .await
        .map_err(|err| err.to_string())?;
    assert!(pinned.pinned_at.is_some());
    assert_eq!(pinned.updated_at, initial_updated_at);
    wait_event(&mut rx, |event| {
        matches!(event, Event::SessionUpdated { session: s } if s.id == session.id && s.pinned_at.is_some())
    })
    .await?;

    // 幂等重复置顶保留原时间戳，不修改 updated_at
    let pinned_again = manager
        .pin_session(&session.id, true)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(pinned_again.pinned_at, pinned.pinned_at);
    assert_eq!(pinned_again.updated_at, initial_updated_at);

    // 归档自动取消置顶，且归档会话禁止置顶
    let archived = manager
        .archive_session(&session.id, true, &LocalGitOps::new())
        .await
        .map_err(|err| err.to_string())?;
    assert!(archived.archived);
    assert!(archived.pinned_at.is_none());
    assert!(manager.pin_session(&session.id, true).await.is_err());

    // 恢复归档后可再次置顶并取消置顶
    let restored = manager
        .archive_session(&session.id, false, &LocalGitOps::new())
        .await
        .map_err(|err| err.to_string())?;
    assert!(!restored.archived);
    let repinned = manager
        .pin_session(&session.id, true)
        .await
        .map_err(|err| err.to_string())?;
    assert!(repinned.pinned_at.is_some());
    let unpinned = manager
        .pin_session(&session.id, false)
        .await
        .map_err(|err| err.to_string())?;
    assert!(unpinned.pinned_at.is_none());

    // 完成一轮对话自动置 unread=true，跨端 mark_session_read 消除未读且不改 updated_at
    manager
        .send_message(&session.id, "测一下已读同步", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let after_turn = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert!(after_turn.session.unread);
    let finished_at = after_turn.session.updated_at;

    let read = manager
        .mark_session_read(&session.id)
        .await
        .map_err(|err| err.to_string())?;
    assert!(!read.unread);
    assert_eq!(read.updated_at, finished_at);
    wait_event(&mut rx, |event| {
        matches!(event, Event::SessionUpdated { session: s } if s.id == session.id && !s.unread)
    })
    .await?;

    manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn dispatch_is_bound_to_owner_and_never_enters_user_queue()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::sessions::{CreateChildParams, SessionError};
    use uuid::Uuid;
    let h = harness().await?;
    let m = &h.manager;
    let parent = m.create_session(mock_params(None, None, None)).await?;
    let child = m
        .create_child_session(CreateChildParams {
            id: Uuid::new_v4().to_string(),
            parent_id: parent.id.clone(),
            roster_row_id: "worker".into(),
            title: "任务".into(),
            provider: ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            permission: PermissionMode::Ask,
            cwd: None,
            worktree_branch: None,
            worktree_base_branch: None,
        })
        .await?;
    let id = Uuid::new_v4();
    assert!(
        m.dispatch_child_turn("other", &child.id, id, "错误派发")
            .await
            .is_err()
    );
    let mut rx = m.subscribe();
    m.dispatch_child_turn(&parent.id, &child.id, id, "block")
        .await?;
    wait_event(
        &mut rx,
        |e| matches!(e, Event::TurnStarted {turn_id, ..} if turn_id == &id.to_string()),
    )
    .await?;
    assert!(matches!(
        m.dispatch_child_turn(&parent.id, &child.id, Uuid::new_v4(), "不得排入用户队列")
            .await,
        Err(SessionError::Busy)
    ));
    assert!(
        m.get_session_detail(&child.id, None, None)
            .await?
            .queue
            .is_empty()
    );
    m.interrupt_session(&child.id).await?;
    wait_event(&mut rx, |e| matches!(e, Event::TurnFinished {turn_id, interrupted: true, ..} if turn_id == &id.to_string())).await?;
    Ok(())
}
