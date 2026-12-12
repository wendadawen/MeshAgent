use super::*;
use mesh_protocol::{LinkLevel, PermissionMode, ProviderKind, SessionStatus};

pub(super) fn sample_session(
    id: &str,
    title: &str,
    cwd: &str,
    updated_at: i64,
    archived: bool,
) -> Session {
    Session {
        id: id.to_owned(),
        title: title.to_owned(),
        provider: ProviderKind::Cursor,
        model: "grok-4.7".to_owned(),
        effort: Some("medium".to_owned()),
        fast: false,
        thinking: false,
        context_tier: Some("256k".to_owned()),
        agent_profiles: None,
        handoff_after_seq: None,
        cwd: Some(cwd.to_owned()),
        permission: PermissionMode::Ask,
        status: SessionStatus::Idle,
        external_id: None,
        parent_id: None,
        archived,
        unread: false,
        pinned_at: None,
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
                external_id: None,
                usage: None,
            },
        )
        .await?;
    let telemetry = store.list_session_telemetry_events("s1").await?;
    assert_eq!(telemetry.len(), 1);
    assert_eq!(telemetry[0].seq, turn.seq);
    assert!(store.list_session_telemetry_events("s2").await?.is_empty());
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
        .save_session_events(&session, vec![Event::SessionCleared, Event::BgTasksChanged])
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

    // 持久化重开验证：父子会话与外部 MCP 跨重启无损恢复，且 reset_busy_sessions 返回准确 ID。
    let parent = sample_session("s-parent", "主会话", "/tmp", 10, false);
    reopened.save_session(&parent).await?;
    let mut busy_child = sample_session("c-busy", "子会话", "/tmp/wt", 20, false);
    busy_child.parent_id = Some("s-parent".into());
    busy_child.status = SessionStatus::Running;
    busy_child.external_id = Some("交接中的原生线程".into());
    busy_child.handoff_after_seq = Some(80);
    busy_child.context_used = Some(15_000);
    reopened.save_session(&busy_child).await?;
    reopened
        .save_external_mcp(&ExternalMcpServer {
            name: "docs".into(),
            command: "npx".into(),
            args: vec!["-y".into(), "docs-mcp".into()],
            env: vec![("TOKEN".into(), "abc".into())],
        })
        .await?;
    drop(reopened);

    let after_restart = SqliteStore::open(&dir).await?;
    let reset_ids = after_restart.reset_busy_sessions(99).await?;
    assert_eq!(reset_ids, vec!["c-busy".to_string()]);
    let c_loaded = after_restart
        .get_session("c-busy")
        .await?
        .ok_or_else(|| StoreError::NotFound("c-busy".into()))?;
    assert_eq!(c_loaded.parent_id.as_deref(), Some("s-parent"));
    assert_eq!(c_loaded.status, SessionStatus::Idle);
    assert_eq!(c_loaded.external_id, None);
    assert_eq!(c_loaded.context_used, None);
    assert_eq!(c_loaded.handoff_after_seq, Some(0));
    assert_eq!(after_restart.list_external_mcps().await?.len(), 1);
    drop(after_restart);
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn migrates_legacy_sessions_table_missing_phase4_columns() -> Result<(), StoreError> {
    let dir = std::env::temp_dir().join(format!("mesh-legacy-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| StoreError::Init(e.to_string()))?;
    let db_path = dir.join("mesh.db");
    let opts = SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .map_err(|e| StoreError::Init(e.to_string()))?;
    // 构造含旧版遗留列的表结构：验证遗留列不解析（含损坏 JSON 也不报错）、不删除、更新回写不覆盖。
    sqlx::query(
        "CREATE TABLE sessions (\
            id TEXT PRIMARY KEY, title TEXT NOT NULL, provider TEXT NOT NULL, \
            model TEXT NOT NULL, cwd TEXT NOT NULL, permission TEXT NOT NULL, \
            status TEXT NOT NULL, external_id TEXT, parent_id TEXT, \
            archived INTEGER NOT NULL, context_used INTEGER, \
            context_limit INTEGER NOT NULL DEFAULT 0, \
            created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, \
            effort TEXT, fast INTEGER NOT NULL DEFAULT 0, thinking INTEGER NOT NULL DEFAULT 0, \
            worktree_branch TEXT, worktree_base_branch TEXT, roster_row_id TEXT, roster_json TEXT)",
    )
    .execute(&pool)
    .await
    .map_err(query_err)?;
    sqlx::query(
        "INSERT INTO sessions (\
            id, title, provider, model, cwd, permission, status, archived, created_at, updated_at, \
            worktree_branch, worktree_base_branch, roster_row_id, roster_json\
        ) VALUES (\
            'legacy-1', '旧库升级', 'cursor', 'grok-4.7', '/tmp', 'ask', 'idle', 0, 1, 5, \
            'mesh/legacy-wt', 'main', 'row-1', '{not-valid-json'\
        )",
    )
    .execute(&pool)
    .await
    .map_err(query_err)?;
    pool.close().await;

    let migrated = SqliteStore::open(&dir).await?;
    let mut loaded = migrated
        .get_session("legacy-1")
        .await?
        .ok_or_else(|| StoreError::NotFound("legacy-1".into()))?;
    assert_eq!(loaded.title, "旧库升级");
    loaded.title = "回写更新".into();
    loaded.unread = true;
    loaded.pinned_at = Some(123_456);
    migrated.save_session(&loaded).await?;
    let reloaded = migrated
        .get_session("legacy-1")
        .await?
        .ok_or_else(|| StoreError::NotFound("legacy-1".into()))?;
    assert_eq!(reloaded.title, "回写更新");
    assert!(reloaded.unread);
    assert_eq!(reloaded.pinned_at, Some(123_456));

    // 直接核对底层 SQLite 列与原始值：遗留列未被删除，且回写后值原样保留。
    let legacy_vals: (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT worktree_branch, worktree_base_branch, roster_row_id, roster_json \
             FROM sessions WHERE id = 'legacy-1'",
    )
    .fetch_one(&migrated.pool)
    .await
    .map_err(query_err)?;
    assert_eq!(
        legacy_vals,
        (
            Some("mesh/legacy-wt".into()),
            Some("main".into()),
            Some("row-1".into()),
            Some("{not-valid-json".into()),
        )
    );
    drop(migrated);
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn retired_child_archive_failed_is_preserved_and_excluded_before_limit()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let retired_json =
        r#"{"type":"child_archive_failed","child_id":"c1","title":"旧子","detail":"wt err"}"#;
    let legacy_ap_json = r#"{"type":"approval_requested","request":{"id":"ap-1","session_id":"s1","tool_name":"shell","summary":"ls","detail":null,"awaiting_parent":true,"created_at":10}}"#;
    // 构造头、中、尾都夹杂已退役 child_archive_failed 的旧库事件序列：
    // 1: retired(s1), 2: legacy approval(s1), 3: retired(s1), 4: retired(None), 5: text_delta(s1), 6: retired(s1)
    for (ts, sid, kind, json) in [
        (10, Some("s1"), "child_archive_failed", retired_json),
        (20, Some("s1"), "approval_requested", legacy_ap_json),
        (30, Some("s1"), "child_archive_failed", retired_json),
        (40, None, "child_archive_failed", retired_json),
        (
            50,
            Some("s1"),
            "text_delta",
            r#"{"type":"text_delta","text":"ok"}"#,
        ),
        (60, Some("s1"), "child_archive_failed", retired_json),
    ] {
        sqlx::query(
            "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES (?, ?, ?, ?)",
        )
        .bind(ts)
        .bind(sid)
        .bind(kind)
        .bind(json)
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    }

    // 0. 末行 6 为退役事件时，对外 latest_seq 为实际可投递的最大序号 5（库内原序号 6 保持不变）。
    assert_eq!(store.latest_seq().await?, 5);
    let raw_max: (i64,) = sqlx::query_as("SELECT COALESCE(MAX(seq), 0) FROM events")
        .fetch_one(&store.pool)
        .await
        .map_err(query_err)?;
    assert_eq!(raw_max.0, 6);

    // 1. 跨会话补齐（limit = 1 逐页推进，不丢夹在中间的有效事件，尾部直接返回空不空转）。
    let p1 = store.list_events_since(0, 1).await?;
    assert_eq!(p1.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2]);
    let p2 = store.list_events_since(p1[0].seq, 1).await?;
    assert_eq!(p2.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![5]);
    assert!(store.list_events_since(p2[0].seq, 1).await?.is_empty());

    // 2. 会话向前分页（limit = 1 逐页向旧翻，跳过尾部与中间旧行，首部旧行不再空转）。
    let b1 = store.list_session_events_before("s1", None, 1).await?;
    assert_eq!(b1.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![5]);
    let b2 = store
        .list_session_events_before("s1", Some(b1[0].seq), 1)
        .await?;
    assert_eq!(b2.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2]);
    assert!(
        store
            .list_session_events_before("s1", Some(b2[0].seq), 1)
            .await?
            .is_empty()
    );

    // 3. 协作区间查询（含 limit = 1 与不同边界组合）。
    let r1 = store
        .list_session_events_range("s1", Some(1), Some(6), 1)
        .await?;
    assert_eq!(r1.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2]);
    let r2 = store
        .list_session_events_range("s1", Some(r1[0].seq + 1), Some(6), 1)
        .await?;
    assert_eq!(r2.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![5]);
    assert!(
        store
            .list_session_events_range("s1", Some(r2[0].seq + 1), Some(6), 1)
            .await?
            .is_empty()
    );
    let r_all = store
        .list_session_events_range("s1", None, None, 10)
        .await?;
    assert_eq!(r_all.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 5]);

    // 4. 数据库原行与原序号必须保留；后续新写入有效事件沿用原自增序号 7，对外 latest_seq 随之推进至 7。
    let preserved: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM events WHERE event_type = 'child_archive_failed'")
            .fetch_one(&store.pool)
            .await
            .map_err(query_err)?;
    assert_eq!(preserved.0, 4);
    let after_retired = store
        .append_event(
            Some("s1"),
            Event::TextDelta {
                text: "after".into(),
            },
        )
        .await?;
    assert_eq!(after_retired.seq, 7);
    assert_eq!(store.latest_seq().await?, 7);
    let tail_next = store.list_events_since(5, 10).await?;
    assert_eq!(tail_next.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![7]);

    // 5. 其他坏行绝不静默吞掉异常。
    sqlx::query(
        "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES (?, ?, ?, ?)",
    )
    .bind(80)
    .bind(Some("s1"))
    .bind("unknown_future_event")
    .bind(r#"{"type":"unknown_future_event"}"#)
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    assert!(matches!(
        store.list_events_since(7, 10).await,
        Err(StoreError::Codec(_))
    ));
    assert!(matches!(
        store.list_session_events_before("s1", None, 10).await,
        Err(StoreError::Codec(_))
    ));
    assert!(matches!(
        store
            .list_session_events_range("s1", Some(6), None, 10)
            .await,
        Err(StoreError::Codec(_))
    ));
    Ok(())
}
