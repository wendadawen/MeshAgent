use super::test_support::{TempDir, sample_session, turn_finished_event};
use super::*;
use crate::storage::{AgentProfile, StoredLink};
use mesh_protocol::{ExternalMcpServer, LinkInfo, PermissionMode, ProviderKind, SessionStatus};

#[tokio::test]
async fn session_crud_search_and_archive() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    store
        .save_session(&sample_session(
            "s1",
            "Hello World",
            "/work/Alpha",
            20,
            false,
        ))
        .await?;
    store
        .save_session(&sample_session("s2", "Notes", "/work/beta", 30, false))
        .await?;
    store
        .save_session(&sample_session("s3", "Old", "/archive", 40, true))
        .await?;

    let active = store.list_sessions(false).await?;
    assert_eq!(active.len(), 2);
    assert_eq!(active[0].id, "s2");
    assert_eq!(active[1].id, "s1");

    let found = store.search_sessions("hello", false, None).await?;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].session_id, "s1");

    let by_cwd = store.search_sessions("BETA", true, None).await?;
    assert_eq!(by_cwd.len(), 1);
    assert_eq!(by_cwd[0].session_id, "s2");

    let all = store.list_sessions(true).await?;
    assert_eq!(all.len(), 3);
    let loaded = store.get_session("s1").await?;
    let Some(loaded) = loaded else {
        return Err(StoreError::Query("missing s1".into()));
    };
    assert_eq!(loaded.provider, ProviderKind::Agy);
    assert_eq!(loaded.permission, PermissionMode::Ask);
    assert_eq!(loaded.context_used, Some(12));
    assert!(store.get_session("missing").await?.is_none());
    Ok(())
}

#[tokio::test]
async fn events_are_strictly_monotonic() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    assert_eq!(store.latest_seq().await?, 0);
    let first = store
        .append_event(
            Some("s1"),
            Event::UserMessage {
                text: "a".into(),
                images: Vec::new(),
                send_key: None,
            },
        )
        .await?;
    let second = store
        .append_event(
            None,
            Event::HubInvalidated {
                scope: mesh_protocol::HubScope::Links,
            },
        )
        .await?;
    let third = store
        .append_event(
            Some("s1"),
            Event::UserMessage {
                text: "c".into(),
                images: Vec::new(),
                send_key: None,
            },
        )
        .await?;
    assert!(first.seq < second.seq && second.seq < third.seq);
    assert!(first.ts <= second.ts && second.ts <= third.ts);
    assert_eq!(store.latest_seq().await?, third.seq);

    let after_first = store.list_events_since(first.seq, 10).await?;
    assert_eq!(after_first.len(), 2);
    assert_eq!(after_first[0].seq, second.seq);
    assert_eq!(after_first[1].seq, third.seq);

    let limited = store.list_events_since(first.seq, 1).await?;
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].seq, second.seq);
    assert!(store.list_events_since(third.seq, 10).await?.is_empty());

    let session_events = store.list_session_events_before("s1", None, 10).await?;
    assert_eq!(
        session_events.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![first.seq, third.seq]
    );
    assert_eq!(
        store
            .list_session_events_before("s1", None, 1)
            .await?
            .iter()
            .map(|e| e.seq)
            .collect::<Vec<_>>(),
        vec![third.seq]
    );
    assert_eq!(
        store
            .list_session_events_before("s1", Some(third.seq), 1)
            .await?
            .iter()
            .map(|e| e.seq)
            .collect::<Vec<_>>(),
        vec![first.seq]
    );
    assert!(
        store
            .list_session_events_before("s1", Some(first.seq), 1)
            .await?
            .is_empty()
    );

    let turn = store
        .append_event(
            Some("s1"),
            turn_finished_event("t1", Some(ProviderKind::Agy)),
        )
        .await?;
    let mut telemetry = Vec::new();
    store
        .scan_session_telemetry_events("s1", 0, i64::MAX as u64, &mut |e| telemetry.push(e))
        .await?;
    assert_eq!(telemetry.len(), 1);
    assert_eq!(telemetry[0].seq, turn.seq);
    telemetry.clear();
    store
        .scan_session_telemetry_events("s2", 0, i64::MAX as u64, &mut |e| telemetry.push(e))
        .await?;
    assert!(telemetry.is_empty());
    Ok(())
}

#[tokio::test]
async fn session_snapshot_rolls_back_when_a_transition_event_cannot_be_saved()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let mut session = sample_session("s1", "原会话", "/tmp", 10, false);
    store.save_session(&session).await?;
    session.title = "切换后的会话".into();
    let result = store
        .save_session_events(
            &session,
            vec![
                Event::TextDelta {
                    text: "rollback".into(),
                },
                Event::BgTasksChanged,
            ],
        )
        .await;
    assert!(result.is_err());
    assert_eq!(store.latest_seq().await?, 0);
    assert_eq!(
        store.get_session("s1").await?.map(|session| session.title),
        Some("原会话".into())
    );
    Ok(())
}

#[tokio::test]
async fn links_accounts_and_file_roundtrip() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let link = StoredLink {
        info: LinkInfo {
            id: "link-1".into(),
            name: "Pixel".into(),
            last_seen_at: 10,
        },
        token_hash: "hash-1".into(),
        paired_at: 10,
    };
    store.save_link(&link).await?;
    store.touch_link("link-1", 99).await?;
    assert!(store.rename_link("link-1", "工作手机").await?);
    assert!(!store.rename_link("missing", "x").await?);
    let found = store.find_link_by_token_hash("hash-1").await?;
    let Some(found) = found else {
        return Err(StoreError::Query("missing hash-1".into()));
    };
    assert_eq!(found.info.last_seen_at, 99);
    assert_eq!(found.info.name, "工作手机");
    let by_id = store.get_link("link-1").await?;
    assert_eq!(by_id.as_ref().map(|l| l.name.as_str()), Some("工作手机"));
    assert_eq!(store.list_links().await?.len(), 1);
    assert_eq!(
        store.list_link_token_hashes().await?,
        vec![("link-1".to_owned(), "hash-1".to_owned())]
    );
    assert!(store.delete_link("link-1").await?);
    assert!(!store.delete_link("link-1").await?);
    assert!(store.find_link_by_token_hash("hash-1").await?.is_none());
    assert!(store.list_link_token_hashes().await?.is_empty());

    store
        .set_meta_batch(&[("node_id", "node-1"), ("k2", "v2")])
        .await?;
    assert_eq!(store.get_meta("node_id").await?.as_deref(), Some("node-1"));
    assert_eq!(store.get_meta("k2").await?.as_deref(), Some("v2"));

    let mcp = ExternalMcpServer {
        name: "browser".into(),
        command: "npx".into(),
        args: vec!["mcp".into()],
        env: vec![("K".into(), "V".into())],
    };
    store.save_external_mcp(&mcp, None).await?;
    assert_eq!(store.list_external_mcps().await?, vec![mcp]);
    assert!(store.delete_external_mcp("browser").await?);
    assert!(store.list_external_mcps().await?.is_empty());

    // 新库不创建已删除的旧编组与 worktree 死列。
    let cols: Vec<(i64, String, String, i64, Option<String>, i64)> =
        sqlx::query_as("PRAGMA table_info(sessions)")
            .fetch_all(&store.pool)
            .await
            .map_err(query_err)?;
    for removed in [
        "worktree_branch",
        "worktree_base_branch",
        "roster_row_id",
        "roster_json",
    ] {
        assert!(
            !cols.iter().any(|c| c.1 == removed),
            "新库不应创建已删除列 {removed}"
        );
    }

    let dir = TempDir::new("roundtrip")?;
    let opened = SqliteStore::open(dir.path()).await?;
    opened.set_meta("k", "v").await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let db_mode = std::fs::metadata(dir.path().join("mesh.db"))
            .map_err(|e| StoreError::Query(e.to_string()))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(db_mode, 0o600);
    }
    let mut busy = sample_session("c-busy", "子会话", "/tmp/wt", 20, false);
    busy.status = SessionStatus::Running;
    busy.external_id = Some("原生线程-1".into());
    busy.context_used = Some(15_000);
    opened.save_session(&busy).await?;
    drop(opened);

    let reopened = SqliteStore::open(dir.path()).await?;
    assert_eq!(reopened.get_meta("k").await?.as_deref(), Some("v"));
    assert_eq!(reopened.reset_busy_sessions(99, &[]).await?, vec!["c-busy"]);
    let loaded = reopened
        .get_session("c-busy")
        .await?
        .ok_or_else(|| StoreError::Query("missing c-busy".into()))?;
    assert_eq!(loaded.status, SessionStatus::Idle);
    assert_eq!(loaded.external_id.as_deref(), Some("原生线程-1"));
    assert_eq!(loaded.context_used, Some(15_000));
    Ok(())
}

#[tokio::test]
async fn unknown_and_corrupt_events_fail_the_whole_page() -> Result<(), StoreError> {
    for (kind, payload) in [
        ("unknown_future_event", r#"{"type":"unknown_future_event"}"#),
        ("text_delta", "损坏的 JSON"),
    ] {
        let store = SqliteStore::open_in_memory().await?;
        let first = store
            .append_event(Some("s1"), Event::TextDelta { text: "前".into() })
            .await?;
        sqlx::query(
            "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES (1, 's1', ?, ?)",
        )
        .bind(kind)
        .bind(payload)
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
        let last = store
            .append_event(Some("s1"), Event::TextDelta { text: "后".into() })
            .await?;
        assert_eq!(store.latest_seq().await?, last.seq);
        assert!(store.list_events_since(0, 2).await.is_err());
        assert!(
            store
                .list_session_events_before("s1", None, 2)
                .await
                .is_err()
        );
        assert!(
            store
                .list_session_events_range("s1", Some(1), None, 2)
                .await
                .is_err()
        );
        assert!(
            store
                .list_session_events_before("s1", Some(last.seq), 1)
                .await
                .is_err()
        );
        assert!(store.list_events_since(first.seq, 1).await.is_err());
        assert_eq!(store.list_events_since(first.seq + 1, 1).await?, [last]);
    }
    Ok(())
}

#[tokio::test]
async fn switch_profiles_and_batched_resume_commit() -> Result<(), StoreError> {
    use mesh_protocol::TurnKind;

    let store = SqliteStore::open_in_memory().await?;
    let mut s = sample_session("s1", "切换与提交测试", "/tmp", 10, false);
    store.save_session(&s).await?;
    assert!(store.get_agent_profiles("s1").await?.is_empty());

    // 1. 原子落盘 Agent 线程档案与切换事件。
    let profile = AgentProfile {
        provider: ProviderKind::Agy,
        model: "gemini-2.5-pro".into(),
        effort: Some("medium".into()),
        fast: false,
        thinking: false,
        context_tier: Some("256k".into()),
        external_id: Some("ext-agy-1".into()),
        last_seq: 12,
    };
    s.provider = ProviderKind::Claude;
    s.model = "claude-sonnet".into();
    let switch_evs = store
        .save_session_switch_events(
            &s,
            std::slice::from_ref(&profile),
            vec![Event::AgentSwitched {
                to_provider: ProviderKind::Claude,
                to_model: "claude-sonnet".into(),
                resumed: Some(false),
            }],
        )
        .await?;
    assert_eq!(switch_evs.len(), 1);
    assert_eq!(store.get_agent_profiles("s1").await?, vec![profile]);

    // 2. 单语句原子暂停翻转与合批落盘：clear_auto_continue_paused=false 保留暂停，为 true 同事务清除。
    assert!(store.try_pause_auto_continue("s1").await?);
    assert!(!store.try_pause_auto_continue("s1").await?);
    s.status = SessionStatus::Running;
    let keep = store
        .save_session_events_and_resume(
            &s,
            vec![Event::TurnStarted {
                turn_id: "t3".into(),
                kind: TurnKind::System,
            }],
            false,
        )
        .await?;
    assert_eq!(keep.len(), 1);
    assert!(store.is_auto_continue_paused("s1").await?);

    let cleared = store
        .save_session_events_and_resume(
            &s,
            vec![
                Event::SessionUpdated {
                    session: Box::new(s.clone()),
                },
                Event::UserMessage {
                    text: "继续".into(),
                    images: Vec::new(),
                    send_key: None,
                },
                Event::TurnStarted {
                    turn_id: "t4".into(),
                    kind: TurnKind::Chat,
                },
            ],
            true,
        )
        .await?;
    assert_eq!(cleared.len(), 3);
    assert!(cleared[0].seq < cleared[1].seq && cleared[1].seq < cleared[2].seq);
    assert!(!store.is_auto_continue_paused("s1").await?);
    Ok(())
}
