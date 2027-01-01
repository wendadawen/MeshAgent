use super::*;
#[tokio::test]
async fn timer_keeps_dispatch_and_returns_only_followup() -> TestResult {
    let h = setup().await?;
    set_delegated(&h, mock_delegation_map(&["mock-a"])).await?;
    let (pid, cid) = create_parent_and_child(&h, "值守").await?;
    let bg = crate::workspace::BackgroundTaskManager::new(
        tokio::sync::broadcast::channel(32).0,
        h.data_dir.clone(),
    );
    h.manager.bind_background_tasks(&bg);
    let mut rx = h.manager.subscribe();
    h.manager
        .dispatch_collab_turn(&pid, &cid, Uuid::new_v4(), "[BLOCK]")
        .await?;
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::ApprovalRequested { .. })
    })
    .await?;
    bg.schedule_timer_duration(
        &cid,
        None,
        std::time::Duration::from_millis(30),
        "复查结论".into(),
    )
    .await?;
    h.manager
        .respond_approval(&cid, "ap-1", mesh_protocol::ApprovalDecision::Allow, None)
        .await?;
    wait_turn_finished(&mut rx, &cid, None).await?;
    wait_turn_finished(&mut rx, &cid, None).await?;
    let result = h.manager.read_collab_turn(&pid, &cid, None, None).await?;
    assert_eq!(result.turn.round, 2);
    assert!(result.text.contains("复查结论"));
    let batch = h
        .manager
        .try_collab_continue_batch(&pid, |items| batch_prompt("wake", items))
        .await?;
    assert_eq!(batch.iter().map(|t| t.round).collect::<Vec<_>>(), [2]);
    wait_turn_finished(&mut rx, &pid, None).await?;
    bg.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn failed_parent_keeps_batch_until_success() -> TestResult {
    let h = setup().await?;
    set_delegated(&h, mock_delegation_map(&["mock-a"])).await?;
    let (pid, cid) = create_parent_and_child(&h, "待确认").await?;
    let mut rx = h.manager.subscribe();
    h.manager
        .dispatch_collab_turn(&pid, &cid, Uuid::new_v4(), "结果")
        .await?;
    wait_turn_finished(&mut rx, &cid, None).await?;
    let batch = h
        .manager
        .try_collab_continue_batch(&pid, |items| batch_prompt("[FAIL]", items))
        .await?;
    assert_eq!(batch.len(), 1);
    let failed = wait_turn_finished(&mut rx, &pid, None).await?;
    assert!(matches!(
        failed.event,
        Event::TurnFinished { ok: false, .. }
    ));
    assert_eq!(
        h.manager.list_collab_turns(&pid, None, true).await?.len(),
        1
    );
    h.manager.send_message(&pid, "继续", vec![], false).await?;
    wait_turn_finished(&mut rx, &pid, None).await?;
    let again = h
        .manager
        .try_collab_continue_batch(&pid, |items| batch_prompt("wake", items))
        .await?;
    assert_eq!(again, batch);
    wait_turn_finished(&mut rx, &pid, None).await?;
    assert!(
        h.manager
            .list_collab_turns(&pid, None, true)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn warmup_rebuilds_prompt_after_partial_read() -> TestResult {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let cfg = FakeDriverConfig {
        open_gate: Some((entered.clone(), release.clone())),
        models: vec!["mock-a".into()],
        ..FakeDriverConfig::new(ProviderKind::Mock)
    };
    let log = cfg.log.clone();
    let h = TestHub::with_drivers("partial", vec![Arc::new(FakeDriver::from_config(cfg))]).await?;
    h.set_delegated(mock_delegation_map(&["mock-a"])).await?;
    let pid = h
        .create_session(
            ProviderKind::Mock,
            Some("mock-a"),
            None,
            Some(PermissionMode::Auto),
        )
        .await?
        .id;
    let cid = h
        .create_child(&pid, "子", "mock-a", PermissionMode::Auto)
        .await?
        .id;
    let mut ids = vec![];
    for round in 1..=2 {
        let id = Uuid::new_v4().to_string();
        h.store
            .upsert_collab_turn(&mesh_protocol::CollabTurn {
                turn_id: id.clone(),
                parent_id: pid.clone(),
                child_id: cid.clone(),
                round,
                status: CollabTurnStatus::Done,
                start_seq: Some(1),
                end_seq: Some(2),
                summary: None,
                error: None,
                handled_at: None,
                created_at: 1,
                finished_at: Some(2),
            })
            .await?;
        ids.push(id);
    }
    let wake = h
        .manager
        .try_collab_continue_batch(&pid, |items| batch_prompt("wake", items));
    let read = async {
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified()).await?;
        h.manager.mark_collab_turns_handled(&pid, &ids[..1]).await?;
        release.notify_one();
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let (batch, done) = tokio::join!(wake, read);
    done?;
    assert_eq!(batch?.len(), 1);
    let sent = log.lock().await;
    assert!(sent[0].contains(&ids[1]) && !sent[0].contains(&ids[0]));
    Ok(())
}

#[tokio::test]
async fn stopped_child_transfers_deferred_question_to_human() -> TestResult {
    let h = setup().await?;
    h.manager
        .set_extra_mcp_provider(Arc::new(|_, _, _| vec![]))
        .await;
    set_delegated(&h, mock_delegation_map(&["mock-a"])).await?;
    let (pid, cid) = create_parent_and_child(&h, "停子").await?;
    let mut rx = h.manager.subscribe();
    h.manager
        .dispatch_collab_turn(&pid, &cid, Uuid::new_v4(), "[DEFERRED_HOLD]")
        .await?;
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::QuestionRequested { .. })
    })
    .await?;
    h.manager.interrupt_owned_child(&pid, &cid).await?;
    wait_turn_finished(&mut rx, &cid, None).await?;
    let detail = h.manager.get_session_detail(&cid, None).await?;
    assert!(
        detail
            .pending_questions
            .iter()
            .any(|q| q.id == "q-def" && !q.awaiting_parent)
    );
    assert!(
        h.manager
            .respond_owned_child_question(&pid, &cid, "q-def", "重启")
            .await
            .is_err()
    );
    assert!(
        h.manager
            .list_collab_turns(&pid, None, true)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn direct_chat_uses_no_slot_and_timer_must_reacquire() -> TestResult {
    let h = setup().await?;
    set_delegated(&h, mock_delegation_map(&["mock-a"])).await?;
    let (pid, cid) = create_parent_and_child(&h, "值守").await?;
    let chat = create_child(&h, &pid, "直聊", "mock-a", PermissionMode::Auto).await?;
    let busy = create_child(&h, &pid, "占满", "mock-a", PermissionMode::Auto).await?;
    h.manager.set_max_running_children(1);
    let mut rx = h.manager.subscribe();
    let source = h
        .manager
        .dispatch_collab_turn(&pid, &cid, Uuid::new_v4(), "第一轮")
        .await?;
    wait_turn_finished(&mut rx, &cid, None).await?;
    h.manager
        .send_message(&chat, "[BLOCK]", vec![], false)
        .await?;
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::ApprovalRequested { .. })
    })
    .await?;
    h.manager
        .dispatch_collab_turn(&pid, &busy, Uuid::new_v4(), "[BLOCK]")
        .await?;
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::ApprovalRequested { .. })
    })
    .await?;
    let notice = crate::workspace::BgWakeNotice {
        session_id: cid.clone(),
        dispatch_id: Some(source.turn_id),
        message: "到点".into(),
    };
    assert!(h.manager.deliver_background(notice.clone()).await.is_err());
    h.manager.interrupt_session(&busy).await?;
    wait_turn_finished(&mut rx, &busy, None).await?;
    h.manager.deliver_background(notice).await?;
    wait_turn_finished(&mut rx, &cid, None).await?;
    assert_eq!(
        h.manager
            .read_collab_turn(&pid, &cid, None, None)
            .await?
            .text,
        "out:到点"
    );
    Ok(())
}
