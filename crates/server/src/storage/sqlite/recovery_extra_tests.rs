//! 启动恢复容错、队列/审批/提问收敛、遥测容错、事件分页上限与历史裁剪单测。

use mesh_protocol::{
    ApprovalDecision, ApprovalRequest, Event, PermissionMode, QuestionItem, QuestionRequest,
    QueuedMessage, SessionStatus,
};

use super::codec::query_err;
use super::test_support::sample_session;
use super::*;

#[tokio::test]
async fn reset_busy_sessions_tolerates_corrupt_row_and_clears_idle_held_queue_and_pending()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let mut healthy = sample_session("s-ok", "健康忙碌", "/work", 10, false);
    healthy.status = SessionStatus::Running;
    let mut corrupt = sample_session("s-bad", "损坏忙碌", "/work", 10, false);
    corrupt.status = SessionStatus::WaitingApproval;
    let mut idle_held = sample_session("s-idle-held", "空闲暂停队列", "/work", 10, false);
    idle_held.status = SessionStatus::Idle;
    store.save_session(&healthy).await?;
    store.save_session(&corrupt).await?;
    store.save_session(&idle_held).await?;

    // V50-052: 破坏 s-bad 的 provider 变体使其无法解码为 Session。
    sqlx::query("UPDATE sessions SET provider = 'removed-provider' WHERE id = 's-bad'")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;

    // V50-715 + V50-053: 最新 queue_updated 损坏，前序 queue_updated held=true 仍须识别并补发清空。
    store
        .append_event(
            Some("s-ok"),
            Event::QueueUpdated {
                queue: vec![QueuedMessage {
                    id: "q1".into(),
                    text: "pending".into(),
                    images: vec![],
                    send_key: None,
                }],
                held: true,
            },
        )
        .await?;
    sqlx::query(
        "INSERT INTO events (ts, session_id, event_type, payload_json) \
         VALUES (2, 's-ok', 'queue_updated', '{corrupt-queue')",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    store
        .append_event(
            Some("s-idle-held"),
            Event::QueueUpdated {
                queue: vec![],
                held: true,
            },
        )
        .await?;

    // V50-1006: 未决审批与提问在重启恢复时补发终态收敛事件。
    store
        .append_event(
            Some("s-ok"),
            Event::ApprovalRequested {
                request: ApprovalRequest {
                    id: "apr-1".into(),
                    session_id: "s-ok".into(),
                    tool_name: "Bash".into(),
                    summary: "ls".into(),
                    detail: None,
                    created_at: 1,
                },
            },
        )
        .await?;
    store
        .append_event(
            Some("s-idle-held"),
            Event::QuestionRequested {
                request: QuestionRequest {
                    id: "qst-1".into(),
                    session_id: "s-idle-held".into(),
                    items: vec![QuestionItem {
                        id: "i1".into(),
                        prompt: "继续吗？".into(),
                        options: vec![],
                        multi_select: false,
                        required: false,
                        allow_text: true,
                    }],
                    deferred: false,
                    awaiting_parent: false,
                    created_at: 2,
                },
            },
        )
        .await?;

    let since = store.latest_seq().await?;
    let mut ids = store.reset_busy_sessions(888, &[]).await?;
    ids.sort();
    assert_eq!(ids, vec!["s-bad", "s-ok"]);

    let ok_s = store
        .get_session("s-ok")
        .await?
        .ok_or_else(|| StoreError::Query("missing s-ok".into()))?;
    assert_eq!(ok_s.status, SessionStatus::Idle);
    let bad_status: String = sqlx::query_scalar("SELECT status FROM sessions WHERE id = 's-bad'")
        .fetch_one(&store.pool)
        .await
        .map_err(query_err)?;
    assert_eq!(bad_status, "idle");

    let catchup = store.list_events_since(since, 100).await?;
    assert!(catchup.iter().any(|e| {
        e.session_id.as_deref() == Some("s-ok")
            && matches!(&e.event, Event::QueueUpdated { queue, held } if queue.is_empty() && !*held)
    }));
    assert!(catchup.iter().any(|e| {
        e.session_id.as_deref() == Some("s-idle-held")
            && matches!(&e.event, Event::QueueUpdated { queue, held } if queue.is_empty() && !*held)
    }));
    assert!(catchup.iter().any(|e| {
        e.session_id.as_deref() == Some("s-ok")
            && matches!(
                &e.event,
                Event::ApprovalResolved { approval_id, decision }
                    if approval_id == "apr-1" && *decision == ApprovalDecision::Deny
            )
    }));
    assert!(catchup.iter().any(|e| {
        e.session_id.as_deref() == Some("s-idle-held")
            && matches!(
                &e.event,
                Event::QuestionResolved { question_id, .. } if question_id == "qst-1"
            )
    }));
    assert!(catchup.iter().any(|e| {
        matches!(&e.event, Event::SessionUpdated { session } if session.id == "s-ok" && session.permission == PermissionMode::Ask)
    }));
    Ok(())
}

#[tokio::test]
async fn telemetry_scan_rejects_corrupt_sql_column_types() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let ev = Event::ContextUpdated {
        used: 100,
        limit: 1024,
        measured: Some(true),
        reset: None,
    };
    let good1 = store.append_event(Some("s"), ev.clone()).await?;
    sqlx::query(
        "INSERT INTO events (ts, session_id, event_type, payload_json) \
         VALUES ('not-an-int', 's', 'context_updated', ?)",
    )
    .bind(serde_json::to_string(&ev).map_err(codec::codec_err)?)
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    let good2 = store.append_event(Some("s"), ev).await?;

    let mut seen = Vec::new();
    assert!(
        store
            .scan_session_telemetry_events("s", 0, good2.seq, &mut |e| seen.push(e.seq))
            .await
            .is_err()
    );
    assert_eq!(seen, vec![good1.seq]);
    Ok(())
}

#[tokio::test]
async fn pagination_handles_seq_zero_negative_seq_clamping_type_mismatch_and_many_types()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    // V50-713: 插入负 seq 行。
    sqlx::query(
        "INSERT INTO events (seq, ts, session_id, event_type, payload_json) \
         VALUES (-5, 1, 's1', 'text_delta', '{\"type\":\"text_delta\",\"text\":\"neg\"}')",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    // V50-966 / V50-301: 插入 seq = 0 行。
    sqlx::query(
        "INSERT INTO events (seq, ts, session_id, event_type, payload_json) \
         VALUES (0, 2, 's1', 'text_delta', '{\"type\":\"text_delta\",\"text\":\"zero\"}')",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    let e1 = store
        .append_event(Some("s1"), Event::TextDelta { text: "one".into() })
        .await?;
    // V50-968: event_type 列与 payload_json 内部 type 不一致。
    sqlx::query(
        "INSERT INTO events (ts, session_id, event_type, payload_json) \
         VALUES (3, 's1', 'text_delta', '{\"type\":\"thinking_delta\",\"text\":\"mismatch\"}')",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;

    assert!(store.list_events_since(0, 10).await.is_err());
    assert!(
        store
            .list_session_events_range_by_types("s1", Some(0), None, &["text_delta"], 10)
            .await
            .is_err()
    );
    sqlx::query("UPDATE events SET event_type='thinking_delta' WHERE seq>?")
        .bind(e1.seq as i64)
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    let since_zero = store.list_events_since(0, 10).await?;
    assert_eq!(since_zero.first().map(|e| e.seq), Some(0));

    assert!(since_zero.iter().all(|env| env.seq <= i64::MAX as u64));

    let filtered = store
        .list_session_events_range_by_types("s1", Some(0), None, &["text_delta"], 10)
        .await?;
    assert_eq!(
        filtered.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![0, e1.seq]
    );

    // V50-214: 传入 1500 个 event_types（含大量重复）不应触发 SQL 变量上限。
    let owned_types: Vec<String> = (0..1500).map(|i| format!("custom_{i}")).collect();
    let mut type_refs: Vec<&str> = owned_types.iter().map(String::as_str).collect();
    type_refs.push("text_delta");
    let many = store
        .list_session_events_range_by_types("s1", Some(0), None, &type_refs, 10)
        .await?;
    assert_eq!(
        many.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![0, e1.seq]
    );
    Ok(())
}

#[tokio::test]
async fn history_budget_returns_question_on_next_page_without_loss() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let _old = store
        .append_event(
            Some("s1"),
            Event::UserMessage {
                text: "旧回合".into(),
                images: vec![],
                send_key: None,
            },
        )
        .await?;
    let last_user = store
        .append_event(
            Some("s1"),
            Event::UserMessage {
                text: "最新问题".into(),
                images: vec![],
                send_key: None,
            },
        )
        .await?;
    let huge_reply = store
        .append_event(
            Some("s1"),
            Event::TextDelta {
                text: "x".repeat(2000),
            },
        )
        .await?;
    let raw = store.history_candidates("s1", None, 10).await?;
    let (page, trimmed) = store.finish_history_page(raw, 500).await?;
    assert!(trimmed);
    assert_eq!(
        page.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![huge_reply.seq]
    );
    let next = store
        .history_candidates("s1", Some(huge_reply.seq), 10)
        .await?;
    let (next, _) = store.finish_history_page(next, 500).await?;
    assert_eq!(next.last(), Some(&last_user));
    Ok(())
}

#[tokio::test]
async fn reset_busy_sessions_archives_idle_zero_turn_orphan_children_only() -> Result<(), StoreError>
{
    let store = SqliteStore::open_in_memory().await?;
    let parent = sample_session("p-root", "主会话", "/work", 10, false);
    let mut orphan = sample_session("c-orphan", "空壳子会话", "/work", 10, false);
    orphan.parent_id = Some("p-root".into());
    orphan.status = SessionStatus::Idle;
    let mut with_turn = sample_session("c-has-turn", "有轮次子会话", "/work", 10, false);
    with_turn.parent_id = Some("p-root".into());
    with_turn.status = SessionStatus::Idle;
    for s in [&parent, &orphan, &with_turn] {
        store.save_session(s).await?;
    }
    store
        .upsert_collab_turn(&super::test_support::sample_turn(
            "t-done",
            "p-root",
            "c-has-turn",
            1,
            mesh_protocol::CollabTurnStatus::Done,
        ))
        .await?;

    let _ = store.reset_busy_sessions(999, &[]).await?;

    assert!(
        !store
            .get_session("p-root")
            .await?
            .ok_or_else(|| StoreError::Query("missing parent".into()))?
            .archived,
        "主会话不得被孤儿子会话清理误归档"
    );
    assert!(
        store
            .get_session("c-orphan")
            .await?
            .ok_or_else(|| StoreError::Query("missing orphan".into()))?
            .archived,
        "idle 且 0 轮次的孤儿子会话必须自动归档"
    );
    assert!(
        !store
            .get_session("c-has-turn")
            .await?
            .ok_or_else(|| StoreError::Query("missing child with turn".into()))?
            .archived,
        "已有协作轮次的子会话不得被误归档"
    );
    let catchup = store.list_events_since(0, 100).await?;
    assert!(catchup.iter().any(|e| {
        matches!(&e.event, Event::SessionUpdated { session } if session.id == "c-orphan" && session.archived)
    }));
    Ok(())
}

#[tokio::test]
async fn reset_busy_sessions_preserves_deferred_questions_only() -> Result<(), StoreError> {
    use mesh_protocol::{ApprovalRequest, QuestionRequest};

    let store = SqliteStore::open_in_memory().await?;
    store
        .save_session(&sample_session("s-def", "异步提问", "/tmp", 10, false))
        .await?;
    store
        .append_event(
            Some("s-def"),
            Event::ApprovalRequested {
                request: ApprovalRequest {
                    id: "ap-1".into(),
                    session_id: "s-def".into(),
                    tool_name: "bash".into(),
                    summary: "run".into(),
                    detail: None,
                    created_at: 11,
                },
            },
        )
        .await?;
    store
        .append_event(
            Some("s-def"),
            Event::QuestionRequested {
                request: QuestionRequest {
                    id: "q-sync".into(),
                    session_id: "s-def".into(),
                    items: vec![],
                    deferred: false,
                    awaiting_parent: false,
                    created_at: 12,
                },
            },
        )
        .await?;
    store
        .append_event(
            Some("s-def"),
            Event::QuestionRequested {
                request: QuestionRequest {
                    id: "q-async".into(),
                    session_id: "s-def".into(),
                    items: vec![],
                    deferred: true,
                    awaiting_parent: false,
                    created_at: 13,
                },
            },
        )
        .await?;

    let since = store.latest_seq().await?;
    let _ = store.reset_busy_sessions(200, &[]).await?;
    let resolved = store.list_events_since(since, 50).await?;
    assert!(resolved.iter().any(|e| matches!(
        &e.event,
        Event::ApprovalResolved { approval_id, .. } if approval_id == "ap-1"
    )));
    assert!(resolved.iter().any(|e| matches!(
        &e.event,
        Event::QuestionResolved { question_id, .. } if question_id == "q-sync"
    )));
    assert!(!resolved.iter().any(|e| matches!(
        &e.event,
        Event::QuestionResolved { question_id, .. } if question_id == "q-async"
    )));
    Ok(())
}
