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
    assert_eq!(
        h.manager.list_collab_children(&pid).await?[0].active_bg_tasks,
        1
    );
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
    // 发送阶段拒绝写回执，成功收尾前恢复。只允许父轮真正完成后写一次。
    h.store.test_collab_sql("CREATE TRIGGER reject_early_ack BEFORE UPDATE OF handled_at ON collab_turns BEGIN SELECT RAISE(ABORT,'ack'); END").await?;
    let again = h
        .manager
        .try_collab_continue_batch(&pid, |items| {
            let (text, ids) = batch_prompt("wake", items);
            (format!("{text}\n[BLOCK]"), ids)
        })
        .await?;
    assert_eq!(again, batch);
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::ApprovalRequested { .. })
    })
    .await?;
    assert_eq!(
        h.manager.list_collab_turns(&pid, None, true).await?.len(),
        1
    );
    h.store
        .test_collab_sql("DROP TRIGGER reject_early_ack")
        .await?;
    h.manager
        .respond_approval(&pid, "ap-1", mesh_protocol::ApprovalDecision::Allow, None)
        .await?;
    wait_turn_finished(&mut rx, &pid, None).await?;
    assert!(
        h.manager
            .try_collab_continue_batch(&pid, |items| batch_prompt("repeat", items))
            .await?
            .is_empty()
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
async fn stopped_child_deferred_question_stays_out_of_user_pending() -> TestResult {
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
            .any(|q| q.id == "q-def" && q.awaiting_parent)
    );
    assert!(h.manager.list_pending().await.1.is_empty());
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
        resume: None,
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

#[tokio::test]
async fn failed_child_creation_and_start_leave_no_partial_rows() -> TestResult {
    let h = setup().await?;
    set_delegated(&h, mock_delegation_map(&["mock-a"])).await?;
    let (pid, cid) = create_parent_and_child(&h, "保留").await?;
    h.store.test_collab_sql("CREATE TRIGGER reject_create BEFORE INSERT ON events WHEN NEW.event_type='session_updated' BEGIN SELECT RAISE(ABORT,'create'); END").await?;
    assert!(
        create_child(&h, &pid, "新建", "mock-a", PermissionMode::Auto)
            .await
            .is_err()
    );
    h.store
        .test_collab_sql("DROP TRIGGER reject_create")
        .await?;
    assert_eq!(h.manager.list_child_sessions(&pid, true).await?.len(), 1);
    h.store.test_collab_sql("CREATE TRIGGER reject_start BEFORE INSERT ON collab_turns BEGIN SELECT RAISE(ABORT,'start'); END").await?;
    assert!(
        h.manager
            .dispatch_collab_turn(&pid, &cid, Uuid::new_v4(), "任务")
            .await
            .is_err()
    );
    let detail = h.manager.get_session_detail(&cid, None).await?;
    assert!(!detail.events.iter().any(|e| matches!(
        e.event,
        Event::TurnStarted { .. } | Event::UserMessage { .. }
    )));
    Ok(())
}

#[tokio::test]
async fn recovery_keeps_exact_completed_child_and_interrupts_only_open_turns() -> TestResult {
    let h = setup().await?;
    set_delegated(&h, mock_delegation_map(&["mock-a"])).await?;
    let (pid, cid) = create_parent_and_child(&h, "恢复").await?;
    let mut rx = h.manager.subscribe();
    h.manager
        .dispatch_collab_turn(&pid, &cid, Uuid::new_v4(), "结论")
        .await?;
    let finished = wait_turn_finished(&mut rx, &cid, None).await?;
    h.store
        .test_collab_sql("UPDATE collab_turns SET status='running',end_seq=NULL,finished_at=NULL")
        .await?;
    h.store
        .reset_busy_sessions(crate::util::now_ms(), &[])
        .await?;
    let result = h
        .store
        .get_collab_turn(&pid, &cid, None)
        .await?
        .ok_or("缺少轮次")?;
    assert_eq!(
        (result.status, result.end_seq, result.handled_at),
        (CollabTurnStatus::Done, Some(finished.seq), None)
    );
    Ok(())
}

#[tokio::test]
async fn replay_byte_cap_keeps_next_page_and_stops_before_direct_chat() -> TestResult {
    let h = setup().await?;
    set_delegated(&h, mock_delegation_map(&["mock-a"])).await?;
    let (pid, cid) = create_parent_and_child(&h, "回看").await?;
    let mut rx = h.manager.subscribe();
    let turn = h
        .manager
        .dispatch_collab_turn(&pid, &cid, Uuid::new_v4(), "[BLOCK]")
        .await?;
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::ApprovalRequested { .. })
    })
    .await?;
    let tid = &turn.turn_id;
    h.store
        .append_event(
            Some(&cid),
            Event::UserSteered {
                turn_id: tid.clone(),
                text: "插图".into(),
                images: vec![mesh_protocol::ImageAttachment {
                    name: "test.png".into(),
                    mime_type: "image/png".into(),
                    data_base64: "A".repeat(9 * 1024 * 1024),
                }],
                send_key: None,
            },
        )
        .await?;
    h.store
        .append_event(
            Some(&cid),
            Event::TextDelta {
                text: "最终结论".into(),
            },
        )
        .await?;
    h.manager
        .respond_approval(&cid, "ap-1", mesh_protocol::ApprovalDecision::Allow, None)
        .await?;
    let end = wait_turn_finished(&mut rx, &cid, None).await?;
    h.manager
        .send_message(&cid, "无关直聊", vec![], false)
        .await?;
    wait_turn_finished(&mut rx, &cid, None).await?;
    let mut cursor = None;
    let mut pages = Vec::new();
    loop {
        let (events, more) = h
            .manager
            .list_collab_turn_events(&pid, &cid, tid, cursor, 200)
            .await?;
        let last = events.last().ok_or("游标必须前进")?.seq;
        assert!(last > cursor.unwrap_or_default() && last <= end.seq);
        cursor = Some(last);
        pages.push(events);
        if !more {
            break;
        }
    }
    assert_eq!(pages.len(), 3);
    assert!(matches!(pages[1].as_slice(),[e] if matches!(e.event,Event::UserSteered{..})));
    assert!(
        pages[2]
            .iter()
            .any(|e| matches!(&e.event,Event::TextDelta{text} if text=="最终结论"))
    );
    assert_eq!(cursor, Some(end.seq));
    let first_seq = pages[0][0].seq;
    let (first, more) = h
        .manager
        .list_collab_turn_events(&pid, &cid, tid, None, 1)
        .await?;
    assert_eq!(first[0].seq, first_seq);
    assert!(more);
    let (last, more) = h
        .manager
        .list_collab_turn_events(&pid, &cid, tid, Some(end.seq - 1), 1)
        .await?;
    assert_eq!(last.len(), 1);
    assert!(!more);
    Ok(())
}

#[tokio::test]
async fn retry_receipts_after_rollback_without_another_parent_turn() -> TestResult {
    let h = setup().await?;
    set_delegated(&h, mock_delegation_map(&["mock-a"])).await?;
    let (pid, cid) = create_parent_and_child(&h, "等待回执").await?;
    let mut rx = h.manager.subscribe();
    let result = h
        .manager
        .dispatch_collab_turn(&pid, &cid, Uuid::new_v4(), "结论")
        .await?;
    wait_turn_finished(&mut rx, &cid, None).await?;
    let live = h.manager.live_for(&pid).await?;
    let finished = crate::sessions::live::FinishedTurn {
        session: h.manager.get_session(&pid).await?,
        receipts: vec![result.turn_id],
        unseen_steers: Vec::new(),
        quiet: false,
        released_answer: None,
        turn_id: Uuid::new_v4().to_string(),
        model_label: "mock-a".into(),
        provider: ProviderKind::Mock,
        duration_ms: 1,
        wait_ms: 0,
        rev: 0,
        emit_compact_boundary: false,
        git_base_sha: None,
    };
    let outcome = crate::sessions::turn::TurnOutcome {
        ok: true,
        interrupted: false,
        error: None,
        usage: None,
        git_base_sha: None,
        git_head_sha: None,
    };
    h.store.test_collab_sql("CREATE TRIGGER reject_receipt BEFORE UPDATE OF handled_at ON collab_turns BEGIN SELECT RAISE(ABORT,'receipt'); END").await?;
    let engine = &h.manager.engine;
    let gate = engine.publish_lock.lock().await;
    let commit =
        crate::sessions::collab::settle_turn_atomic(engine, &live, &finished, None, outcome, None);
    // 发布锁按 FIFO 授予。先让收尾进入等待，再排入故障恢复，保证恢复发生在首个事务回滚后。
    let repair = async {
        drop(gate);
        let _barrier = engine.publish_lock.lock().await;
        assert!(
            h.store
                .list_session_events_range_by_types(&pid, None, None, &["turn_finished"], 1)
                .await?
                .is_empty()
        );
        h.store
            .test_collab_sql("DROP TRIGGER reject_receipt")
            .await?;
        Ok::<_, crate::storage::StoreError>(())
    };
    let (committed, repaired) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(biased;commit,repair)
    })
    .await?;
    committed?;
    repaired?;
    let events = h
        .store
        .list_session_events_range_by_types(&pid, None, None, &["turn_finished"], 5)
        .await?;
    assert_eq!(events.len(), 1);
    assert!(
        h.manager
            .list_collab_turns(&pid, None, true)
            .await?
            .is_empty()
    );
    Ok(())
}
