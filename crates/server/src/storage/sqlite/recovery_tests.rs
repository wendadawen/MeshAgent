//! 启动恢复事务与列表逐行容错解码单测。

use super::tests::sample_session;
use super::*;
use mesh_protocol::{CollabTurn, CollabTurnStatus, ErrorCode, SessionStatus};

async fn save_busy(
    store: &SqliteStore,
    id: &str,
    parent: Option<&str>,
    status: SessionStatus,
) -> Result<(), StoreError> {
    let mut session = sample_session(id, id, "/work", 10, false);
    session.status = status;
    session.parent_id = parent.map(str::to_owned);
    store.save_session(&session).await
}

async fn events_of(store: &SqliteStore, id: &str) -> Result<Vec<EventEnvelope>, StoreError> {
    store.list_session_events_before(id, None, 100).await
}

async fn seed_busy_with_running_turn(store: &SqliteStore) -> Result<(), StoreError> {
    save_busy(store, "a", None, SessionStatus::Running).await?;
    save_busy(store, "b", None, SessionStatus::WaitingApproval).await?;
    save_busy(store, "c", None, SessionStatus::Idle).await?;
    save_busy(store, "kid", Some("a"), SessionStatus::Idle).await?;
    store
        .upsert_collab_turn(&CollabTurn {
            turn_id: "t1".into(),
            parent_id: "a".into(),
            child_id: "kid".into(),
            round: 1,
            status: CollabTurnStatus::Running,
            start_seq: None,
            end_seq: None,
            summary: None,
            error: None,
            handled_at: None,
            created_at: 5,
            finished_at: None,
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn reset_busy_sessions_persists_recovery_event_in_same_transaction() -> Result<(), StoreError>
{
    let store = SqliteStore::open_in_memory().await?;
    seed_busy_with_running_turn(&store).await?;

    let mut ids = store.reset_busy_sessions(500).await?;
    ids.sort();
    assert_eq!(ids, ["a", "b"]);
    for id in ["a", "b"] {
        let session = store
            .get_session(id)
            .await?
            .ok_or_else(|| StoreError::Query(format!("缺少会话 {id}")))?;
        assert_eq!(
            (session.status, session.updated_at),
            (SessionStatus::Idle, 500)
        );
        let events = events_of(&store, id).await?;
        assert_eq!(events.len(), 1, "{id} 必须恰有一条恢复事件");
        let Event::TurnFinished {
            turn_id,
            ok,
            interrupted,
            error,
            ..
        } = &events[0].event
        else {
            return Err(StoreError::Query(format!("{id} 的事件不是 TurnFinished")));
        };
        assert_eq!(
            (turn_id.as_str(), *ok, *interrupted),
            ("recovered-500", false, true)
        );
        assert_eq!(error.as_ref().map(|e| e.code), Some(ErrorCode::AgentExited));
    }
    assert!(events_of(&store, "c").await?.is_empty());
    let turn = store.get_collab_turn("a", "kid", Some("t1")).await?;
    assert_eq!(turn.map(|t| t.status), Some(CollabTurnStatus::Interrupted));

    // 幂等：无忙碌会话时不再写事件。
    assert!(store.reset_busy_sessions(900).await?.is_empty());
    assert_eq!(events_of(&store, "a").await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn reset_busy_sessions_rolls_back_everything_when_event_write_fails() -> Result<(), StoreError>
{
    let store = SqliteStore::open_in_memory().await?;
    seed_busy_with_running_turn(&store).await?;
    sqlx::query(
        "CREATE TRIGGER fail_event_insert BEFORE INSERT ON events \
         BEGIN SELECT RAISE(ABORT, '模拟事件写入失败'); END",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;

    assert!(store.reset_busy_sessions(500).await.is_err());
    for (id, status) in [
        ("a", SessionStatus::Running),
        ("b", SessionStatus::WaitingApproval),
    ] {
        let session = store
            .get_session(id)
            .await?
            .ok_or_else(|| StoreError::Query(format!("缺少会话 {id}")))?;
        assert_eq!(
            (session.status, session.updated_at),
            (status, 10),
            "{id} 必须整体回滚"
        );
    }
    let turn = store.get_collab_turn("a", "kid", Some("t1")).await?;
    assert_eq!(turn.map(|t| t.status), Some(CollabTurnStatus::Running));
    Ok(())
}

#[tokio::test]
async fn list_queries_skip_undecodable_rows_but_get_session_still_errors() -> Result<(), StoreError>
{
    let store = SqliteStore::open_in_memory().await?;
    save_busy(&store, "p", None, SessionStatus::Idle).await?;
    save_busy(&store, "good", Some("p"), SessionStatus::Idle).await?;
    save_busy(&store, "bad-enum", Some("p"), SessionStatus::Idle).await?;
    save_busy(&store, "bad-type", Some("p"), SessionStatus::Idle).await?;
    sqlx::query("UPDATE sessions SET provider = 'unknown-provider' WHERE id = 'bad-enum'")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    sqlx::query("UPDATE sessions SET fast = 'oops' WHERE id = 'bad-type'")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;

    let ids = |sessions: Vec<Session>| sessions.into_iter().map(|s| s.id).collect::<Vec<_>>();
    let listed = ids(store.list_sessions(true, None).await?);
    assert!(listed.contains(&"p".to_owned()) && listed.contains(&"good".to_owned()));
    assert!(!listed.iter().any(|id| id.starts_with("bad")));
    assert_eq!(ids(store.list_child_sessions("p", true).await?), ["good"]);
    assert!(store.get_session("bad-enum").await.is_err());
    assert!(store.get_session("bad-type").await.is_err());
    Ok(())
}

#[tokio::test]
async fn list_external_mcps_skips_corrupted_rows_without_failing() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let good = ExternalMcpServer {
        name: "good-mcp".into(),
        command: "npx".into(),
        args: vec!["-y".into(), "demo".into()],
        env: Vec::new(),
    };
    store.save_external_mcp(&good).await?;
    sqlx::query("INSERT INTO external_mcps (name, payload_json) VALUES ('bad-mcp', '{corrupt')")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    let list = store.list_external_mcps().await?;
    assert_eq!(list, vec![good]);
    Ok(())
}

#[tokio::test]
async fn list_session_events_range_by_types_filters_and_paginates() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let start = store
        .append_event(
            Some("s1"),
            Event::TurnStarted {
                turn_id: "t1".into(),
                kind: mesh_protocol::TurnKind::Chat,
            },
        )
        .await?;
    for i in 0..10 {
        store
            .append_event(
                Some("s1"),
                Event::ThinkingDelta {
                    text: format!("thought-{i}"),
                },
            )
            .await?;
    }
    let delta = store
        .append_event(
            Some("s1"),
            Event::TextDelta {
                text: "final".into(),
            },
        )
        .await?;
    let end = store
        .append_event(
            Some("s1"),
            Event::TurnFinished {
                turn_id: "t1".into(),
                ok: true,
                interrupted: false,
                error: None,
                duration_ms: 1,
                wait_ms: 0,
                model: None,
                provider: None,
                usage: None,
            },
        )
        .await?;
    let types = &[
        "text_delta",
        "stream_rollback",
        "turn_started",
        "turn_finished",
    ];
    let p1 = store
        .list_session_events_range_by_types("s1", Some(start.seq), Some(end.seq), types, 2)
        .await?;
    assert_eq!(
        p1.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![start.seq, delta.seq]
    );
    let p2 = store
        .list_session_events_range_by_types("s1", Some(delta.seq + 1), Some(end.seq), types, 2)
        .await?;
    assert_eq!(p2.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![end.seq]);
    assert!(
        store
            .list_session_events_range_by_types("s1", Some(start.seq), Some(end.seq), &[], 10)
            .await?
            .is_empty()
    );
    Ok(())
}
