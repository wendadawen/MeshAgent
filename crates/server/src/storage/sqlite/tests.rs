use super::*;
use mesh_protocol::{PermissionMode, ProviderKind, SessionStatus};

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
        agent_models: Default::default(),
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
    busy_child.context_used = Some(15_000);
    reopened.save_session(&busy_child).await?;
    reopened.set_handoff_after_seq("c-busy", Some(80)).await?;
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
    assert_eq!(
        after_restart
            .get_session_handoff("c-busy")
            .await?
            .handoff_after_seq,
        Some(0)
    );
    assert_eq!(after_restart.list_external_mcps().await?.len(), 1);
    drop(after_restart);
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn event_queries_paginate_strictly_without_legacy_event_filters() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let s1 = store
        .append_event(Some("s1"), Event::TextDelta { text: "a".into() })
        .await?
        .seq;
    let s2 = store
        .append_event(
            None,
            Event::HubInvalidated {
                scope: mesh_protocol::HubScope::Links,
            },
        )
        .await?
        .seq;
    let s3 = store
        .append_event(Some("s1"), Event::TextDelta { text: "b".into() })
        .await?
        .seq;
    assert_eq!(store.latest_seq().await?, s3);

    // 逐页增量补齐、会话向前翻页与区间查询保持一致。
    let p1 = store.list_events_since(0, 1).await?;
    assert_eq!(p1.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![s1]);
    let p2 = store.list_events_since(s1, 2).await?;
    assert_eq!(p2.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![s2, s3]);
    assert!(store.list_events_since(s3, 1).await?.is_empty());

    let b1 = store.list_session_events_before("s1", None, 1).await?;
    assert_eq!(b1.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![s3]);
    let b2 = store.list_session_events_before("s1", Some(s3), 1).await?;
    assert_eq!(b2.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![s1]);
    assert!(
        store
            .list_session_events_before("s1", Some(s1), 1)
            .await?
            .is_empty()
    );

    let r1 = store
        .list_session_events_range("s1", Some(s1), Some(s3), 1)
        .await?;
    assert_eq!(r1.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![s1]);
    let r2 = store
        .list_session_events_range("s1", Some(s1 + 1), Some(s3), 1)
        .await?;
    assert_eq!(r2.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![s3]);

    // v4 不再为已退役 child_archive_failed 保留专有过滤：遇到未知/已退役事件直接返回 Codec 错误。
    for (kind, payload) in [
        (
            "child_archive_failed",
            r#"{"type":"child_archive_failed","child_id":"c1","title":"旧子","detail":"err"}"#,
        ),
        ("unknown_future_event", r#"{"type":"unknown_future_event"}"#),
    ] {
        let isolated = SqliteStore::open_in_memory().await?;
        sqlx::query(
            "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES (1, 's1', ?, ?)",
        )
        .bind(kind)
        .bind(payload)
        .execute(&isolated.pool)
        .await
        .map_err(query_err)?;
        assert_eq!(isolated.latest_seq().await?, 1);
        assert!(matches!(
            isolated.list_events_since(0, 10).await,
            Err(StoreError::Codec(_))
        ));
        assert!(matches!(
            isolated.list_session_events_before("s1", None, 10).await,
            Err(StoreError::Codec(_))
        ));
        assert!(matches!(
            isolated
                .list_session_events_range("s1", Some(1), None, 10)
                .await,
            Err(StoreError::Codec(_))
        ));
    }
    Ok(())
}

#[tokio::test]
async fn restricted_rows_never_count_as_paired_or_get_promoted() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    for level in ["write", "unknown"] {
        sqlx::query("INSERT INTO links (id, name, level, token_hash, paired_at, last_seen_at) VALUES (?1, '旧设备', ?1, ?1, 1, 1)")
            .bind(level).execute(&store.pool).await.map_err(query_err)?;
        assert!(store.find_link_by_token_hash(level).await?.is_none());
        assert!(store.get_link(level).await?.is_none());
        assert!(!store.rename_link(level, "重命名").await?);
        assert!(!store.delete_link(level).await?);
        assert!(
            store
                .save_link(&StoredLink {
                    info: LinkInfo {
                        id: level.into(),
                        name: "新设备".into(),
                        last_seen_at: 2,
                    },
                    token_hash: "replacement".into(),
                    paired_at: 2,
                })
                .await
                .is_err()
        );
    }
    assert!(store.list_links().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn checkpoint_handoff_queries_and_batched_resume_commit() -> Result<(), StoreError> {
    use mesh_protocol::{ContextResetKind, TurnKind};

    let store = SqliteStore::open_in_memory().await?;
    let mut s = sample_session("s1", "索引查询测试", "/tmp", 10, false);
    store.save_session(&s).await?;

    // 空会话：无断点、无可交接事件。
    assert_eq!(store.latest_checkpoint_seq("s1").await?, None);
    assert!(!store.has_handoff_events_after("s1", 0).await?);

    // 写入一组非交接控制事件，仍不算存在可交接对话历史。
    store
        .append_event(
            Some("s1"),
            Event::SessionUpdated {
                session: Box::new(s.clone()),
            },
        )
        .await?;
    assert!(!store.has_handoff_events_after("s1", 0).await?);

    // 正常回合结束后：可查到交接事件与精确断点序号。
    let u1 = store
        .append_event(
            Some("s1"),
            Event::UserMessage {
                text: "第一问".into(),
                images: Vec::new(),
            },
        )
        .await?;
    let f1 = store
        .append_event(
            Some("s1"),
            Event::TurnFinished {
                turn_id: "t1".into(),
                ok: true,
                interrupted: false,
                error: None,
                duration_ms: 10,
                wait_ms: 0,
                model: None,
                provider: None,
                usage: None,
            },
        )
        .await?;
    assert!(store.has_handoff_events_after("s1", 0).await?);
    assert!(!store.has_handoff_events_after("s1", u1.seq).await?);
    assert_eq!(store.latest_checkpoint_seq("s1").await?, Some(f1.seq));

    // 失败轮次不覆盖最近成功检查点；切换/Switch 重置后旧断点被阻断。
    store
        .append_event(
            Some("s1"),
            Event::TurnFinished {
                turn_id: "t2".into(),
                ok: false,
                interrupted: false,
                error: None,
                duration_ms: 5,
                wait_ms: 0,
                model: None,
                provider: None,
                usage: None,
            },
        )
        .await?;
    assert_eq!(store.latest_checkpoint_seq("s1").await?, Some(f1.seq));

    store
        .append_event(
            Some("s1"),
            Event::ContextUpdated {
                used: 0,
                limit: 0,
                measured: Some(false),
                reset: Some(ContextResetKind::Switch),
            },
        )
        .await?;
    assert_eq!(store.latest_checkpoint_seq("s1").await?, None);

    // 存量 v4 库中遗留的 session_cleared 行仍保持交接边界并在解码时优雅跳过。
    sqlx::query(
        "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES (100, 's1', 'session_cleared', '{\"type\":\"session_cleared\"}')",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    assert!(!store.has_handoff_events_after("s1", 0).await?);
    let legacy_clear_read = store.list_session_events_before("s1", None, 20).await?;
    assert!(!legacy_clear_read.is_empty());

    // 存量 v4 库中旧版 context_updated(reset=clear) 与旧版单题 question_requested 均无损兼容解码。
    sqlx::query(
        "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES \
         (101, 's1', 'context_updated', '{\"type\":\"context_updated\",\"used\":0,\"limit\":0,\"measured\":false,\"reset\":\"clear\"}'), \
         (102, 's1', 'question_requested', '{\"type\":\"question_requested\",\"request\":{\"id\":\"q-old\",\"session_id\":\"s1\",\"prompt\":\"继续吗\",\"options\":[{\"id\":\"y\",\"label\":\"是\"}],\"created_at\":102}}')",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    let decoded = store.list_session_events_before("s1", None, 5).await?;
    assert!(decoded.iter().any(|env| matches!(
        &env.event,
        Event::ContextUpdated {
            reset: Some(ContextResetKind::Switch),
            ..
        }
    )));
    assert!(decoded.iter().any(|env| matches!(
        &env.event,
        Event::QuestionRequested { request }
            if request.id == "q-old"
                && request.items.len() == 1
                && request.items[0].prompt == "继续吗"
                && request.items[0].options.len() == 1
    )));
    let telemetry = store.list_session_telemetry_events("s1").await?;
    assert!(telemetry.iter().any(|env| matches!(
        &env.event,
        Event::ContextUpdated {
            reset: Some(ContextResetKind::Switch),
            ..
        }
    )));

    // 合批落盘：clear_auto_continue_paused=false 保留暂停标记；为 true 时同事务原子清除并落盘多事件。
    assert!(store.set_auto_continue_paused("s1", true).await?);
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
    assert!(store.has_handoff_events_after("s1", 0).await?);
    Ok(())
}
