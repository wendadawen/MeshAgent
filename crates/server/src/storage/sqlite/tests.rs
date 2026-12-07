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
        status: if archived {
            SessionStatus::Archived
        } else {
            SessionStatus::Idle
        },
        account_id: None,
        external_id: None,
        parent_id: None,
        worktree_branch: None,
        roster_row_id: None,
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

    let session_events = store.list_session_events("s1", 10).await?;
    assert_eq!(session_events.len(), 2);
    assert_eq!(session_events[0].seq, first.seq);
    assert_eq!(session_events[1].seq, third.seq);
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
    assert_eq!(store.list_links().await?.len(), 1);
    assert!(store.delete_link("link-1").await?);
    assert!(!store.delete_link("link-1").await?);
    assert!(store.find_link_by_token_hash("hash-1").await?.is_none());

    store
        .set_meta_batch(&[("node_id", "node-1"), ("k2", "v2")])
        .await?;
    assert_eq!(store.get_meta("node_id").await?.as_deref(), Some("node-1"));
    assert_eq!(store.get_meta("k2").await?.as_deref(), Some("v2"));

    let account = AccountProfile {
        id: "acc-1".into(),
        provider: ProviderKind::Mock,
        label: "测试账号".into(),
        home_dir: None,
        api_base_url: None,
        has_api_key: false,
        proxy_url: None,
        block_cn_direct: true,
    };
    store.save_account(&account).await?;
    assert_eq!(store.list_accounts().await?, vec![account]);
    store.set_account_secret("acc-1", Some("sk-test")).await?;
    assert_eq!(
        store.get_account_secret("acc-1").await?.as_deref(),
        Some("sk-test")
    );
    assert!(store.delete_account("acc-1").await?);
    assert!(store.get_account_secret("acc-1").await?.is_none());

    let mcp = ExternalMcpServer {
        name: "browser".into(),
        command: "npx".into(),
        args: vec!["mcp".into()],
        env: vec![("K".into(), "V".into())],
    };
    store.save_external_mcp(&mcp).await?;
    assert_eq!(store.list_external_mcps().await?, vec![mcp]);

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
