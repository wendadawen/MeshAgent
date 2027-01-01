use super::*;
use crate::sessions::test_support::TestResult;

#[tokio::test]
async fn failed_creation_leaves_no_empty_row() -> TestResult {
    let h = harness().await?;
    h.store.reject_session_update_for_test("").await?;
    assert!(
        h.create_session(ProviderKind::Mock, None, None, None)
            .await
            .is_err()
    );
    assert!(h.store.list_sessions(true, None).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn failed_reorder_keeps_both_pins_and_events() -> TestResult {
    let h = harness().await?;
    let mut ids = vec![];
    for n in [1, 2] {
        let mut s = h
            .create_session(ProviderKind::Mock, None, None, None)
            .await?;
        s.pinned_at = Some(n);
        h.store.save_session(&s).await?;
        ids.push(s.id);
    }
    let before = h.store.latest_seq().await?;
    h.store.reject_session_update_for_test(&ids[1]).await?;
    assert!(h.manager.reorder_pinned_sessions(&ids).await.is_err());
    for (idx, id) in ids.iter().enumerate() {
        assert_eq!(
            h.manager.get_session(id).await?.pinned_at,
            Some(idx as i64 + 1)
        );
        assert_eq!(
            h.manager.stored_session(id).await?.pinned_at,
            Some(idx as i64 + 1)
        );
    }
    assert_eq!(h.store.latest_seq().await?, before);
    Ok(())
}
#[tokio::test]
async fn mark_read_survives_overlapping_pin_and_rename() -> TestResult {
    for pin in [true, false] {
        let h = harness().await?;
        let m = &h.manager;
        let sid = h
            .create_session(ProviderKind::Mock, None, None, None)
            .await?
            .id;
        let mut rx = m.subscribe();
        m.send_message(&sid, "完成", vec![], false).await?;
        wait_event(&mut rx, |ev| matches!(ev, Event::TurnFinished { .. })).await?;
        let guard = m.engine.publish_lock.lock().await;
        let edit = async {
            if pin {
                m.pin_session(&sid, true).await
            } else {
                m.rename_session(&sid, "新标题").await
            }
        };
        // 看过结果后另一端改名会推进版本，但没有新结果，已读仍应生效。
        let seen = m.get_session(&sid).await?.updated_at;
        let read = m.mark_session_read(&sid, seen);
        tokio::pin!(edit, read);
        assert!(futures_util::poll!(&mut edit).is_pending());
        assert!(futures_util::poll!(&mut read).is_pending());
        drop(guard);
        let (_, read) = tokio::try_join!(edit, read)?;
        assert!(!read.unread);
        let stored = m.stored_session(&sid).await?;
        assert!(!stored.unread);
        if pin {
            assert!(stored.pinned_at.is_some());
        } else {
            assert_eq!(stored.title, "新标题");
        }
    }
    Ok(())
}

#[tokio::test]
async fn cold_summary_includes_oldest_unanswered_after_128_pairs() -> TestResult {
    let mut h = harness().await?;
    let s = h
        .create_session(ProviderKind::Mock, None, None, None)
        .await?;
    let mut events = Vec::new();
    for i in 0..=128 {
        let id = i.to_string();
        events.push(Event::QuestionRequested {
            request: mesh_protocol::QuestionRequest {
                id: id.clone(),
                session_id: s.id.clone(),
                deferred: true,
                awaiting_parent: false,
                created_at: i,
                items: vec![mesh_protocol::QuestionItem {
                    id: "p".into(),
                    prompt: "待处理".into(),
                    options: vec![],
                    multi_select: false,
                    required: false,
                    allow_text: true,
                }],
            },
        });
        if i > 0 {
            events.push(Event::QuestionResolved {
                question_id: id,
                answer: "已答".into(),
                resolved_by: mesh_protocol::DecisionActor::Human,
            });
        }
    }
    h.store.save_session_events(&s, events).await?;
    let m = h.restart_manager().await;
    assert_eq!(
        m.list_sessions(false, None).await?[0]
            .pending_summary
            .as_deref(),
        Some("待处理")
    );
    assert_eq!(m.list_pending().await.1[0].id, "0");
    m.mark_session_read(&s.id, m.get_session(&s.id).await?.updated_at)
        .await?;
    let d = m.get_session_detail(&s.id, None).await?;
    assert_eq!(d.pending_questions[0].id, "0");
    assert_eq!(d.session.pending_summary.as_deref(), Some("待处理"));
    Ok(())
}

#[tokio::test]
async fn detail_queue_matches_committed_history_during_memory_update() -> TestResult {
    let h = harness().await?;
    let m = &h.manager;
    let sid = h
        .create_session(ProviderKind::Mock, None, None, None)
        .await?
        .id;
    let mut rx = m.subscribe();
    events::start_blocked(m, &mut rx, &sid, "block").await?;
    m.send_message(&sid, "即将撤回", vec![], false).await?;
    // 模拟撤回事务已提交但内存尚未更新的窗口。
    let session = m.stored_session(&sid).await?;
    let saved = h
        .store
        .save_session_events(
            &session,
            vec![Event::QueueUpdated {
                queue: vec![],
                held: false,
            }],
        )
        .await?;
    let detail = m.get_session_detail(&sid, None).await?;
    assert_eq!(detail.stats.ok_or("缺统计")?.as_of_seq, saved[0].seq);
    assert!(detail.queue.is_empty());
    Ok(())
}

#[tokio::test]
async fn reorder_commits_pending_finish_before_advancing_revision() -> TestResult {
    let h = harness().await?;
    let m = &h.manager;
    let mut ids = Vec::new();
    for n in [1, 2] {
        let mut s = h
            .create_session(ProviderKind::Mock, None, None, None)
            .await?;
        s.pinned_at = Some(n);
        h.store.save_session(&s).await?;
        ids.push(s.id);
    }
    let live = m.live_for(&ids[0]).await?;
    let (rev, session) = {
        let mut state = live.inner.lock().await;
        state.session.unread = true;
        state.snapshot()
    };
    let changed = m.reorder_pinned_sessions(&ids).await?;
    live.persist_snapshot(&m.engine, rev, &session, None)
        .await?;
    let stored = m.stored_session(&ids[0]).await?;
    assert_eq!(stored.pinned_at, changed[0].pinned_at);
    assert!(stored.unread);
    Ok(())
}

#[tokio::test]
async fn failed_read_does_not_hide_unread_in_memory() -> TestResult {
    let h = harness().await?;
    let mut s = h
        .create_session(ProviderKind::Mock, None, None, None)
        .await?;
    s.unread = true;
    h.store.save_session(&s).await?;
    h.store.reject_session_update_for_test(&s.id).await?;
    let before = h.store.latest_seq().await?;
    for _ in 0..2 {
        assert!(
            h.manager
                .mark_session_read(&s.id, s.updated_at)
                .await
                .is_err()
        );
        assert!(h.manager.get_session(&s.id).await?.unread);
    }
    assert_eq!(h.store.latest_seq().await?, before);
    Ok(())
}
