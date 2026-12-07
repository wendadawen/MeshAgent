use super::*;
use mesh_protocol::{LinkLevel, PermissionMode, ProviderKind, SessionStatus};

fn sample_session(id: &str, title: &str, cwd: &str, updated_at: i64, archived: bool) -> Session {
    Session {
        id: id.to_owned(),
        title: title.to_owned(),
        provider: ProviderKind::Cursor,
        model: "grok-4.7".to_owned(),
        effort: Some("medium".to_owned()),
        fast: false,
        thinking: false,
        cwd: Some(cwd.to_owned()),
        permission: PermissionMode::Ask,
        status: SessionStatus::Idle,
        external_id: None,
        parent_id: None,
        worktree_branch: None,
        roster_row_id: None,
        roster: mesh_protocol::SessionRoster::default(),
        archived,
        context_used: Some(12),
        context_limit: 0,
        process_alive: false,
        created_at: 1,
        updated_at,
    }
}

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

    let active = store.list_sessions(false, None).await?;
    assert_eq!(active.len(), 2);
    assert_eq!(active[0].id, "s2");
    assert_eq!(active[1].id, "s1");

    let found = store.list_sessions(false, Some("hello")).await?;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, "s1");

    let by_cwd = store.list_sessions(true, Some("BETA")).await?;
    assert_eq!(by_cwd.len(), 1);
    assert_eq!(by_cwd[0].id, "s2");

    let all = store.list_sessions(true, None).await?;
    assert_eq!(all.len(), 3);
    let loaded = store.get_session("s1").await?;
    let Some(loaded) = loaded else {
        return Err(StoreError::NotFound("s1".into()));
    };
    assert_eq!(loaded.provider, ProviderKind::Cursor);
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
            },
        )
        .await?;
    let second = store.append_event(None, Event::SessionCleared).await?;
    let third = store
        .append_event(
            Some("s1"),
            Event::UserMessage {
                text: "c".into(),
                images: Vec::new(),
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
    assert_eq!(session_events.len(), 2);
    assert_eq!(session_events[0].seq, first.seq);
    assert_eq!(session_events[1].seq, third.seq);

    let turn = store
        .append_event(
            Some("s1"),
            Event::TurnFinished {
                turn_id: "t1".into(),
                ok: true,
                interrupted: false,
                error: None,
                duration_ms: 100,
                wait_ms: 0,
                model: None,
                provider: Some(ProviderKind::Cursor),
                usage: None,
            },
        )
        .await?;
    let telemetry = store.list_session_telemetry_events("s1").await?;
    assert_eq!(telemetry.len(), 1);
    assert_eq!(telemetry[0].seq, turn.seq);
    let turns = store.list_turn_events_since(0).await?;
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].seq, turn.seq);
    Ok(())
}

#[tokio::test]
async fn links_accounts_and_file_roundtrip() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let link = StoredLink {
        info: LinkInfo {
            id: "link-1".into(),
            name: "Pixel".into(),
            level: LinkLevel::Write,
            paired_at: 10,
            last_seen_at: 10,
        },
        token_hash: "hash-1".into(),
    };
    store.save_link(&link).await?;
    store.touch_link("link-1", 99).await?;
    assert!(store.rename_link("link-1", "工作手机").await?);
    assert!(!store.rename_link("missing", "x").await?);
    let found = store.find_link_by_token_hash("hash-1").await?;
    let Some(found) = found else {
        return Err(StoreError::NotFound("hash-1".into()));
    };
    assert_eq!(found.info.last_seen_at, 99);
    assert_eq!(found.info.name, "工作手机");
    let by_id = store.get_link("link-1").await?;
    assert_eq!(by_id.as_ref().map(|l| l.name.as_str()), Some("工作手机"));
    assert_eq!(store.list_links().await?.len(), 1);
    assert!(store.delete_link("link-1").await?);
    assert!(!store.delete_link("link-1").await?);
    assert!(store.find_link_by_token_hash("hash-1").await?.is_none());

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
    store.save_external_mcp(&mcp).await?;
    assert_eq!(store.list_external_mcps().await?, vec![mcp]);
    assert!(store.delete_external_mcp("browser").await?);
    assert!(store.list_external_mcps().await?.is_empty());

    let mut with_roster = sample_session("s-roster", "编组会话", "/tmp", 10, false);
    with_roster.roster.rows.push(mesh_protocol::RosterRow {
        id: "r1".into(),
        provider: ProviderKind::Codex,
        model: "gpt-5".into(),
        effort: Some("high".into()),
        fast: false,
        thinking: true,
        permission: Some(PermissionMode::Auto),
        count: 3,
    });
    with_roster.roster.silent_wake_minutes = 8;
    store.save_session(&with_roster).await?;
    let loaded = store
        .get_session("s-roster")
        .await?
        .ok_or_else(|| StoreError::NotFound("s-roster".into()))?;
    assert_eq!(loaded.roster, with_roster.roster);

    let dir = std::env::temp_dir().join(format!("mesh-sqlite-{}", uuid::Uuid::new_v4()));
    let opened = SqliteStore::open(&dir).await?;
    opened.set_meta("k", "v").await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let db_mode = std::fs::metadata(dir.join("mesh.db"))
            .map_err(|e| StoreError::Query(e.to_string()))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(db_mode, 0o600);
    }
    drop(opened);
    let reopened = SqliteStore::open(&dir).await?;
    assert_eq!(reopened.get_meta("k").await?.as_deref(), Some("v"));
    drop(reopened);
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
