//! 会话管理器单元测试（续）：审批中断、上下文压缩、归档休眠与清空上下文。

use super::*;

#[tokio::test]
async fn approval_and_interrupt_hold_queue() -> Result<(), String> {
    let Harness {
        manager,
        log,
        interrupts,
        approvals,
        dir,
    } = harness().await?;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(
            ProviderKind::Mock,
            None,
            None,
            None,
            false,
            false,
            Some(dir.to_string_lossy().into_owned()),
            None,
            None,
        )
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
        .create_session(
            ProviderKind::Mock,
            None,
            None,
            None,
            false,
            false,
            Some(dir.to_string_lossy().into_owned()),
            None,
            None,
        )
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
        .create_session(
            ProviderKind::Mock,
            None,
            None,
            None,
            false,
            false,
            cwd.clone(),
            None,
            None,
        )
        .await
        .map_err(|err| err.to_string())?;
    let busy_s = manager
        .create_session(
            ProviderKind::Mock,
            None,
            None,
            None,
            false,
            false,
            cwd,
            None,
            None,
        )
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
        .archive_session(&idle_s.id, true)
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
async fn clear_session_resets_context_keeps_history_and_rejects_busy() -> Result<(), String> {
    let Harness { manager, dir, .. } = harness().await?;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(
            ProviderKind::Mock,
            None,
            None,
            None,
            false,
            false,
            Some(dir.to_string_lossy().into_owned()),
            None,
            None,
        )
        .await
        .map_err(|err| err.to_string())?;
    manager
        .send_message(&session.id, "first", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let before = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert!(before.session.external_id.is_some());

    let cleared = manager
        .clear_session(&session.id)
        .await
        .map_err(|err| err.to_string())?;
    assert!(cleared.external_id.is_none());
    assert_eq!(cleared.context_used, Some(0));
    assert!(manager.driver_of(&session.id).await.is_none());

    let after = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert!(
        after
            .events
            .iter()
            .any(|env| matches!(env.event, Event::UserMessage { .. }))
    );
    assert!(
        after
            .events
            .iter()
            .any(|env| matches!(env.event, Event::SessionCleared))
    );

    manager
        .send_message(&session.id, "block", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::ApprovalRequested { .. })
    })
    .await?;
    assert!(manager.clear_session(&session.id).await.is_err());

    manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn get_session_detail_paginates_on_turn_boundaries() -> Result<(), String> {
    let Harness { manager, dir, .. } = harness().await?;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(
            ProviderKind::Mock,
            None,
            None,
            None,
            false,
            false,
            Some(dir.to_string_lossy().into_owned()),
            Some("分页测试".into()),
            Some(PermissionMode::Auto),
        )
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
