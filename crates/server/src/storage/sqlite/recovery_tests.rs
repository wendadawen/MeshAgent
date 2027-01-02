//! 启动恢复事务与列表逐行容错解码单测。

use super::test_support::{
    TempDir, sample_session, sample_turn, turn_finished_event, user_image_event,
};
use super::*;
use mesh_protocol::{CollabTurnStatus, ErrorCode, ExternalMcpServer, SessionStatus};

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
    for id in ["a", "b"] {
        store
            .append_event(
                Some(id),
                Event::TurnStarted {
                    turn_id: format!("run-{id}"),
                    kind: mesh_protocol::TurnKind::Chat,
                },
            )
            .await?;
    }
    save_busy(store, "c", None, SessionStatus::Idle).await?;
    save_busy(store, "kid", Some("a"), SessionStatus::Idle).await?;
    let mut turn = sample_turn("t1", "a", "kid", 1, CollabTurnStatus::Running);
    turn.created_at = 5;
    store.upsert_collab_turn(&turn).await?;
    Ok(())
}

#[tokio::test]
async fn reset_busy_sessions_persists_recovery_event_in_same_transaction() -> Result<(), StoreError>
{
    let store = SqliteStore::open_in_memory().await?;
    seed_busy_with_running_turn(&store).await?;

    let mut ids = store.reset_busy_sessions(500, &[]).await?;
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
        assert_eq!(events.len(), 2, "{id} 必须恰有一条恢复事件");
        let Event::TurnFinished {
            turn_id,
            ok,
            interrupted,
            error,
            ..
        } = &events[1].event
        else {
            return Err(StoreError::Query(format!("{id} 的事件不是 TurnFinished")));
        };
        assert_eq!(
            (turn_id.as_str(), *ok, *interrupted),
            (format!("run-{id}").as_str(), false, true)
        );
        assert_eq!(error.as_ref().map(|e| e.code), Some(ErrorCode::AgentExited));
    }
    assert!(events_of(&store, "c").await?.is_empty());
    let turn = store.get_collab_turn("a", "kid", Some("t1")).await?;
    assert_eq!(turn.map(|t| t.status), Some(CollabTurnStatus::Interrupted));

    // 幂等：无忙碌会话时不再写事件。
    assert!(store.reset_busy_sessions(900, &[]).await?.is_empty());
    assert_eq!(events_of(&store, "a").await?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn reset_busy_sessions_enqueues_recovered_turn_for_fts_search() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    save_busy(&store, "s-rec", None, SessionStatus::Running).await?;
    store
        .append_event(
            Some("s-rec"),
            Event::TurnStarted {
                turn_id: "t-rec".into(),
                kind: mesh_protocol::TurnKind::Chat,
            },
        )
        .await?;
    store
        .append_event(
            Some("s-rec"),
            Event::TextDelta {
                text: "CRASH_RECOVERY_INDEXED_TOKEN 异常中断前已输出正文".into(),
            },
        )
        .await?;
    // 尚未收到 TurnFinished 前无法搜到未封口回合正文。
    assert!(
        store
            .search_sessions("CRASH_RECOVERY_INDEXED_TOKEN", false, Some(5))
            .await?
            .is_empty()
    );

    assert_eq!(store.reset_busy_sessions(777, &[]).await?, vec!["s-rec"]);
    let hits = store
        .search_sessions("CRASH_RECOVERY_INDEXED_TOKEN", false, Some(5))
        .await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, "s-rec");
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

    assert!(store.reset_busy_sessions(500, &[]).await.is_err());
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
async fn list_and_get_session_reject_undecodable_rows() -> Result<(), StoreError> {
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

    assert!(store.list_sessions(true).await.is_err());
    assert!(store.list_child_sessions("p", true).await.is_err());
    assert!(store.get_session("good").await?.is_some());
    assert!(store.get_session("bad-enum").await.is_err());
    assert!(store.get_session("bad-type").await.is_err());
    Ok(())
}

#[tokio::test]
async fn list_external_mcps_rejects_corrupted_rows() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let good = ExternalMcpServer {
        name: "good-mcp".into(),
        command: "npx".into(),
        args: vec!["-y".into(), "demo".into()],
        env: Vec::new(),
    };
    store.save_external_mcp(&good, None).await?;
    sqlx::query("INSERT INTO external_mcps (name, payload_json) VALUES ('bad-mcp', '{corrupt')")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    assert!(store.list_external_mcps().await.is_err());
    sqlx::query("DELETE FROM external_mcps WHERE name='bad-mcp'")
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
        .append_event(Some("s1"), turn_finished_event("t1", None))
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

#[tokio::test]
async fn rolled_back_session_events_clean_new_blobs_without_removing_committed_ones()
-> Result<(), Box<dyn std::error::Error>> {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use mesh_protocol::ImageAttachment;

    let dir = TempDir::new("blob-rb")?;
    let store = SqliteStore::open(dir.path()).await?;
    let att_dir = dir.attachments_dir();
    let committed_bytes = vec![0x11; 64];
    let rollback_bytes = vec![0x22; 64];
    let committed_path =
        attachments::blob_path(&att_dir, &crate::util::sha256_hex(&committed_bytes)).unwrap();
    let rollback_path =
        attachments::blob_path(&att_dir, &crate::util::sha256_hex(&rollback_bytes)).unwrap();

    let (committed_ev, _) = user_image_event("已提交", "keep.png", &committed_bytes);
    store.append_event(Some("s1"), committed_ev).await?;
    assert!(committed_path.is_file());

    let mut bad_session = sample_session("s1", "bad", "/tmp", 1, false);
    bad_session.status = SessionStatus::Running;
    bad_session.context_used = Some(u64::MAX);
    let err = store
        .save_session_events(
            &bad_session,
            vec![Event::UserMessage {
                text: "回滚".into(),
                images: vec![
                    ImageAttachment {
                        name: "new.png".into(),
                        mime_type: "image/png".into(),
                        data_base64: STANDARD.encode(&rollback_bytes),
                    },
                    ImageAttachment {
                        name: "dup.png".into(),
                        mime_type: "image/png".into(),
                        data_base64: STANDARD.encode(&committed_bytes),
                    },
                ],
                send_key: None,
            }],
        )
        .await;
    assert!(err.is_err());
    assert!(!rollback_path.exists());
    assert!(committed_path.is_file());

    let orphan_path = attachments::blob_path(&att_dir, &"f".repeat(64)).unwrap();
    std::fs::create_dir_all(orphan_path.parent().unwrap())?;
    std::fs::write(&orphan_path, b"orphan")?;
    assert!(orphan_path.is_file());

    drop(store);
    let reopened = SqliteStore::open(dir.path()).await?;
    assert!(!orphan_path.exists());
    assert!(committed_path.is_file());
    assert_eq!(reopened.prune_orphan_attachments().await?, 0);
    Ok(())
}

#[tokio::test]
async fn list_session_events_range_by_types_desc_finds_latest_past_64_switches()
-> Result<(), Box<dyn std::error::Error>> {
    use mesh_protocol::ProviderKind;

    let store = SqliteStore::open_in_memory().await?;
    let mut last_seq = 0;
    for i in 0..70u32 {
        let to_provider = if i == 69 {
            ProviderKind::Claude
        } else {
            ProviderKind::Mock
        };
        let env = store
            .append_event(
                Some("s1"),
                Event::AgentSwitched {
                    to_provider,
                    to_model: "m2".into(),
                    resumed: Some(false),
                },
            )
            .await?;
        last_seq = env.seq;
    }
    let latest = store
        .list_session_events_range_by_types_desc(
            "s1",
            Some(1),
            Some(last_seq),
            &["agent_switched"],
            1,
        )
        .await?;
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].seq, last_seq);
    assert!(matches!(
        latest[0].event,
        Event::AgentSwitched {
            to_provider: ProviderKind::Claude,
            ..
        }
    ));
    Ok(())
}

#[tokio::test]
async fn list_session_events_range_by_types_desc_hydrates_externalized_images()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("desc-hydrate")?;
    let store = SqliteStore::open(dir.path()).await?;
    let (ev, expected_b64) = user_image_event(
        "倒序查图",
        "pic.png",
        &[0x89, b'P', b'N', b'G', 1, 2, 3, 4, 5, 6],
    );
    let saved = store.append_event(Some("s1"), ev).await?;
    let desc = store
        .list_session_events_range_by_types_desc(
            "s1",
            Some(saved.seq),
            Some(saved.seq),
            &["user_message"],
            1,
        )
        .await?;
    assert_eq!(desc.len(), 1);
    super::test_support::assert_user_image_b64(&desc[0].event, &expected_b64);
    Ok(())
}

#[tokio::test]
async fn list_session_events_range_by_types_desc_union_dedups_and_rejects_corrupt_rows()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let first = store
        .append_event(
            Some("s1"),
            Event::TextDelta {
                text: "first".into(),
            },
        )
        .await?;
    store
        .append_event(
            Some("s1"),
            Event::ThinkingDelta {
                text: "ignored".into(),
            },
        )
        .await?;
    let mid = store
        .append_event(Some("s1"), turn_finished_event("t1", None))
        .await?;
    // 在倒序多类型窗口中间插入损坏 JSON，拒绝整页，修复后仍按序去重。
    sqlx::query(
        "INSERT INTO events (ts, session_id, event_type, payload_json) \
         VALUES (1, 's1', 'text_delta', '{corrupt')",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    let last = store
        .append_event(
            Some("s1"),
            Event::TextDelta {
                text: "last".into(),
            },
        )
        .await?;

    let types = &["text_delta", "turn_finished", "text_delta"];
    assert!(
        store
            .list_session_events_range_by_types_desc("s1", Some(1), None, types, 2)
            .await
            .is_err()
    );
    sqlx::query("DELETE FROM events WHERE payload_json='{corrupt'")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    let page1 = store
        .list_session_events_range_by_types_desc("s1", Some(1), None, types, 2)
        .await?;
    assert_eq!(
        page1.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![last.seq, mid.seq]
    );
    let page2 = store
        .list_session_events_range_by_types_desc("s1", Some(1), Some(mid.seq - 1), types, 2)
        .await?;
    assert_eq!(
        page2.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![first.seq]
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn open_rejects_symlink_db_and_data_dir_before_connecting()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new("open-symlink")?;
    let victim = dir.path().join("victim.db");
    std::fs::write(&victim, b"do-not-touch")?;
    symlink(&victim, dir.path().join("mesh.db"))?;
    assert!(SqliteStore::open(dir.path()).await.is_err());
    assert_eq!(std::fs::read(&victim)?, b"do-not-touch");

    let link_dir =
        std::env::temp_dir().join(format!("mesh-sqlite-dirlink-{}", uuid::Uuid::new_v4()));
    symlink(dir.path(), &link_dir)?;
    let res = SqliteStore::open(&link_dir).await;
    let _ = std::fs::remove_file(&link_dir);
    assert!(res.is_err());

    // mesh.db-journal 为软链时同样必须在建连前拒绝。
    let journal_dir = TempDir::new("open-journal-symlink")?;
    let journal_victim = journal_dir.path().join("victim.journal");
    std::fs::write(&journal_victim, b"keep")?;
    symlink(&journal_victim, journal_dir.path().join("mesh.db-journal"))?;
    assert!(SqliteStore::open(journal_dir.path()).await.is_err());
    assert_eq!(std::fs::read(&journal_victim)?, b"keep");
    Ok(())
}
