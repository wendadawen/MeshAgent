//! 队列状态机与 `commit_queue_edit_with_resume` 先落内存再广播单元测试。

use super::*;

fn queued(items: &[&str]) -> VecDeque<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn wake_backlog_merges_into_one_turn_in_order() {
    let mut queue = queued(&["任务 A 完成", "任务 B 完成", "任务 C 失败"]);
    let merged = drain_wake_batch(&mut queue);
    assert_eq!(
        merged.as_deref(),
        Some("任务 A 完成\n\n任务 B 完成\n\n任务 C 失败")
    );
    assert!(queue.is_empty());
    assert!(drain_wake_batch(&mut queue).is_none());
}

#[test]
fn oversized_backlog_splits_into_batches_without_dropping_the_oldest() {
    let big = "甲".repeat(MAX_WAKE_BATCH_CHARS - 3);
    let mut queue = queued(&[&big, "紧随其后", "第三条"]);
    // 首批只含最旧一条（再并入任何一条都会超限），其余顺序保留给下一批。
    assert!(drain_wake_batch(&mut queue).is_some_and(|first| first == big));
    assert_eq!(
        drain_wake_batch(&mut queue).as_deref(),
        Some("紧随其后\n\n第三条")
    );

    // 单条自身超限也必须完整成批，不截断不丢失。
    let huge = "乙".repeat(MAX_WAKE_BATCH_CHARS + 5);
    let mut queue = queued(&[&huge, "后续"]);
    assert!(drain_wake_batch(&mut queue).is_some_and(|first| first == huge));
    assert_eq!(drain_wake_batch(&mut queue).as_deref(), Some("后续"));
}

#[test]
fn validate_base64_non_empty_enforces_strict_rfc4648() {
    for valid in ["YQ==", "YWI=", "YWJj", "AAAA"] {
        assert!(validate_base64_non_empty(valid).is_ok(), "应接受 {valid}");
    }
    for invalid in ["", "YQ=", "Y*Jj", "Y=Jj", "YR==", "YWJ=", "YW\nJj"] {
        assert!(
            validate_base64_non_empty(invalid).is_err(),
            "应拒绝 {invalid:?}"
        );
    }
}

#[test]
fn queue_enqueue_budget_enforces_count_and_image_base64_caps() {
    let mut queue = VecDeque::new();
    for i in 0..MAX_QUEUE_LEN {
        queue.push_back(QueuedMessage {
            id: format!("q-{i}"),
            text: String::new(),
            images: Vec::new(),
            queued_at: i as i64,
        });
    }
    assert!(check_queue_enqueue_budget(&queue, 0, 0).is_err());

    queue.clear();
    queue.push_back(QueuedMessage {
        id: "img-1".into(),
        text: String::new(),
        images: vec![ImageAttachment {
            name: "a.png".into(),
            mime_type: "image/png".into(),
            data_base64: "A".repeat(MAX_QUEUE_IMAGES_BASE64_BYTES),
        }],
        queued_at: 1,
    });
    assert!(check_queue_enqueue_budget(&queue, 0, 4).is_err());
    assert!(check_queue_enqueue_budget(&queue, 0, 0).is_ok());
}

#[tokio::test]
async fn commit_queue_edit_leaves_memory_clean_when_sqlite_write_fails()
-> crate::sessions::test_support::TestResult {
    use crate::sessions::test_support::TestHub;
    use mesh_protocol::ProviderKind;

    let hub = TestHub::with_mock("queue-atomic").await?;
    let s = hub
        .create_session(ProviderKind::Mock, None, None, None)
        .await?;
    hub.manager.wake_session(&s.id).await?;
    let live = hub.manager.live_for(&s.id).await?;
    {
        let mut st = live.inner.lock().await;
        st.begin_test_turn("t-1");
        st.session.status = SessionStatus::Running;
        st.queue.push_back(QueuedMessage {
            id: "q-1".into(),
            text: "第一条".into(),
            images: Vec::new(),
            queued_at: 1,
        });
        st.queue.push_back(QueuedMessage {
            id: "q-2".into(),
            text: "第二条".into(),
            images: Vec::new(),
            queued_at: 2,
        });
    }

    hub.store.set_fail_append_event_for_test(true);
    let res = live
        .commit_queue_edit(
            &hub.manager.engine,
            |state| {
                let mut snap = queue_snapshot(&state.queue);
                let item = snap.remove(1);
                snap.insert(0, item);
                Ok((snap, false, ()))
            },
            |state, ()| {
                if let Some(item) = state.queue.remove(1) {
                    state.queue.push_front(item);
                }
                state.gate = QueueGate::Promoting;
                if let Some(turn) = state.current_turn.as_mut() {
                    turn.interrupting = true;
                }
            },
        )
        .await;
    assert!(matches!(res, Err(SessionError::Storage(_))));
    {
        let st = live.inner.lock().await;
        assert_eq!(st.gate, QueueGate::Open);
        assert!(!st.interrupting());
        assert_eq!(st.queue[0].id, "q-1");
        assert_eq!(st.queue[1].id, "q-2");
    }
    assert!(matches!(
        hub.manager.promote_queued_message(&s.id, "q-2").await,
        Err(SessionError::Storage(_))
    ));
    {
        let st = live.inner.lock().await;
        assert_eq!(st.gate, QueueGate::Open);
        assert!(!st.interrupting());
        assert_eq!(st.queue[0].id, "q-1");
        assert_eq!(st.queue[1].id, "q-2");
    }
    hub.store.set_fail_append_event_for_test(false);

    // 订阅端收到 QueueUpdated 瞬间，内存队列必须已反映新状态（含 clear_auto_continue_paused）。
    let mut rx = hub.manager.subscribe();
    for clear_paused in [false, true] {
        let target_id = if clear_paused {
            "q-after-2"
        } else {
            "q-after-1"
        };
        live.commit_queue_edit_with_resume(
            &hub.manager.engine,
            clear_paused,
            None,
            |st| {
                let mut snap = queue_snapshot(&st.queue);
                snap.push(QueuedMessage {
                    id: target_id.into(),
                    text: "新消息".into(),
                    images: Vec::new(),
                    queued_at: 3,
                });
                Ok((snap, false, target_id))
            },
            |st, tid| {
                st.queue.push_back(QueuedMessage {
                    id: tid.into(),
                    text: "新消息".into(),
                    images: Vec::new(),
                    queued_at: 3,
                });
            },
        )
        .await?;
        let mut saw = false;
        while let Ok(env) = rx.try_recv() {
            if let Event::QueueUpdated { .. } = env.event {
                assert!(
                    live.inner
                        .lock()
                        .await
                        .queue
                        .iter()
                        .any(|q| q.id == target_id)
                );
                saw = true;
            }
        }
        assert!(saw, "应收到 clear_paused={clear_paused} 的 QueueUpdated");
    }
    hub.manager.shutdown_all().await;
    Ok(())
}
