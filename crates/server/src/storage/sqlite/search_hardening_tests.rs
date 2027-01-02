//! 全文搜索索引容错、队列溢出自愈、分词归一化、Links 唯一约束与级联删除单测。

use mesh_protocol::{CollabTurnStatus, Event, ExternalMcpServer, LinkInfo};

use super::codec::query_err;
use super::search::{BACKFILL_CURSOR_KEY, BACKFILL_DONE_KEY, ensure_search_fts, upsert_doc_tx};
use super::test_support::{TempDir, sample_session, sample_turn};
use super::*;
use crate::storage::StoredLink;

#[tokio::test]
async fn unicode_case_fold_in_search_sessions_and_external_mcps_and_link_errors()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    store
        .save_session(&sample_session(
            "s-cafe",
            "CAFÉ 讨论",
            "/repo/Über",
            10,
            false,
        ))
        .await?;
    assert_eq!(store.search_sessions("café", false, None).await?.len(), 1);
    assert_eq!(store.search_sessions("über", false, None).await?.len(), 1);

    let mcp1 = ExternalMcpServer {
        name: "CAFÉ".into(),
        command: "npx".into(),
        args: vec![],
        env: vec![],
    };
    let mcp2 = ExternalMcpServer {
        name: "café".into(),
        command: "npx".into(),
        args: vec![],
        env: vec![],
    };
    store.save_external_mcp(&mcp1, None).await?;
    assert!(matches!(
        store.save_external_mcp(&mcp2, None).await,
        Err(StoreError::Conflict(_))
    ));

    // V50-967: 重复 token_hash 返回 Conflict；列类型损坏显式报错。
    let link = StoredLink {
        info: LinkInfo {
            id: "l1".into(),
            name: "Mac".into(),
            last_seen_at: 1,
        },
        token_hash: "dup-hash".into(),
        paired_at: 1,
    };
    store.save_link(&link).await?;
    let mut dup = link.clone();
    dup.info.id = "l2".into();
    assert!(matches!(
        store.save_link(&dup).await,
        Err(StoreError::Conflict(_))
    ));
    sqlx::query("UPDATE links SET last_seen_at = 'bad-int' WHERE id = 'l1'")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    assert!(store.get_link("l1").await.is_err());
    assert!(store.find_link_by_token_hash("dup-hash").await.is_err());
    Ok(())
}

#[tokio::test]
async fn fts_rejects_bad_schema_and_cascades_session_delete() -> Result<(), StoreError> {
    let bad = SqliteStore::open_in_memory().await?;
    sqlx::query("DROP TABLE session_search_fts")
        .execute(&bad.pool)
        .await
        .map_err(query_err)?;
    sqlx::query("CREATE VIRTUAL TABLE session_search_fts USING fts5(wrong_col)")
        .execute(&bad.pool)
        .await
        .map_err(query_err)?;
    assert!(matches!(
        ensure_search_fts(&bad.pool).await,
        Err(StoreError::Init(_))
    ));

    // V50-962: DELETE FROM sessions 自动级联清理 events / collab_turns / session_search_docs / session_search_fts。
    let store = SqliteStore::open_in_memory().await?;
    let p = sample_session("p-del", "删除主会话", "/tmp", 10, false);
    let mut c = sample_session("c-del", "删除子会话", "/tmp", 11, false);
    c.parent_id = Some("p-del".into());
    store.save_session(&p).await?;
    store.save_session(&c).await?;
    store
        .append_event(
            Some("p-del"),
            Event::UserMessage {
                text: "CASCADE_DEL_TOKEN".into(),
                images: vec![],
                send_key: None,
            },
        )
        .await?;
    store
        .upsert_collab_turn(&sample_turn(
            "t-del",
            "p-del",
            "c-del",
            1,
            CollabTurnStatus::Done,
        ))
        .await?;
    store.wait_search_backfill().await;
    sqlx::query("DELETE FROM sessions WHERE id = 'p-del'")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    let ev_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE session_id = 'p-del'")
        .fetch_one(&store.pool)
        .await
        .map_err(query_err)?;
    let turn_cnt: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM collab_turns WHERE parent_id = 'p-del'")
            .fetch_one(&store.pool)
            .await
            .map_err(query_err)?;
    let doc_cnt: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM session_search_docs WHERE session_id = 'p-del'")
            .fetch_one(&store.pool)
            .await
            .map_err(query_err)?;
    assert_eq!((ev_cnt, turn_cnt, doc_cnt), (0, 0, 0));
    Ok(())
}

#[tokio::test]
async fn fts_tokenizes_middle_dot_emoji_fullwidth_eszett_and_over_32_clauses()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let mut s1 = sample_session("s-tok", "ア・イ 🚀 ＡＢＣ Straße", "/tmp", 10, false);
    s1.cwd = None;
    let mut s2 = sample_session("s-no-dot", "アイ", "/tmp", 11, false);
    s2.cwd = None;
    store.save_session(&s1).await?;
    store.save_session(&s2).await?;

    // U+30FB: 'ア・イ' 不得误命中 'アイ'。
    let dot_hits = store.search_sessions("ア・イ", false, Some(10)).await?;
    assert_eq!(dot_hits.len(), 1);
    assert_eq!(dot_hits[0].session_id, "s-tok");

    // V50-300: Emoji、全角拉丁、德语 ß/ss。
    assert_eq!(store.search_sessions("🚀", false, Some(5)).await?.len(), 1);
    assert_eq!(store.search_sessions("abc", false, Some(5)).await?.len(), 1);
    assert_eq!(
        store
            .search_sessions("strasse", false, Some(5))
            .await?
            .len(),
        1
    );

    // V50-297: >32 子句不静默丢弃第 33 个必含词。
    let words: Vec<String> = (0..35).map(|i| format!("w{i}")).collect();
    let msg_with_all = words.join(" ");
    store
        .append_event(
            Some("s-tok"),
            Event::UserMessage {
                text: msg_with_all.clone(),
                images: vec![],
                send_key: None,
            },
        )
        .await?;
    let mut missing_tail = words[..33].join(" ");
    missing_tail.push_str(" differenttail");
    store
        .append_event(
            Some("s-no-dot"),
            Event::UserMessage {
                text: missing_tail,
                images: vec![],
                send_key: None,
            },
        )
        .await?;
    let hits = store
        .search_sessions(&msg_with_all, false, Some(10))
        .await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, "s-tok");
    Ok(())
}

#[tokio::test]
async fn fts_handles_pre_session_events_reparent_cleanup_and_orphan_rowid() -> Result<(), StoreError>
{
    let store = SqliteStore::open_in_memory().await?;
    // V50-293: 事件先于 save_session 写入，save_session 后可搜。
    store
        .append_event(
            Some("s-early"),
            Event::UserMessage {
                text: "EARLY_EVENT_BEFORE_SESSION".into(),
                images: vec![],
                send_key: None,
            },
        )
        .await?;
    store.flush_search().await;
    store
        .save_session(&sample_session("s-early", "后建会话", "/tmp", 10, false))
        .await?;
    let early_hits = store
        .search_sessions("EARLY_EVENT_BEFORE_SESSION", false, Some(5))
        .await?;
    assert_eq!(early_hits.len(), 1);
    assert_eq!(early_hits[0].session_id, "s-early");

    // V50-298: 顶层会话转为子会话后清除 FTS 幽灵行。
    let mut became_child = sample_session("s-early", "后建会话", "/tmp", 11, false);
    became_child.parent_id = Some("other-parent".into());
    store.save_session(&became_child).await?;
    assert!(
        store
            .search_sessions("EARLY_EVENT_BEFORE_SESSION", true, Some(5))
            .await?
            .is_empty()
    );

    // V50-960: session_search_fts 残留孤儿 rowid=1 时，新文档插入不得冲突丢失。
    let fresh = SqliteStore::open_in_memory().await?;
    fresh
        .save_session(&sample_session("s-orphan", "孤儿测试", "/tmp", 10, false))
        .await?;
    fresh.flush_search().await;
    sqlx::query("DELETE FROM session_search_docs")
        .execute(&fresh.pool)
        .await
        .map_err(query_err)?;
    sqlx::query(
        "INSERT OR REPLACE INTO session_search_fts (rowid, session_id, source_key, raw_text, tokens) \
         VALUES (2, 'ghost', 'meta', 'ghost', 'ghost')",
    )
    .execute(&fresh.pool)
    .await
    .map_err(query_err)?;
    let mut tx = fresh
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    upsert_doc_tx(&mut tx, "s-orphan", "msg:1", "RECOVERED_AFTER_ORPHAN_ROWID").await?;
    tx.commit().await.map_err(query_err)?;
    let orphan_hits = fresh
        .search_sessions("RECOVERED_AFTER_ORPHAN_ROWID", false, Some(5))
        .await?;
    assert_eq!(orphan_hits.len(), 1);
    Ok(())
}

#[tokio::test]
async fn fts_recovers_from_queue_overflow_in_process_and_corrupt_backfill_meta_or_payload()
-> Result<(), StoreError> {
    // V50-694: 并发创建 1200 个会话打满 1024 队列，flush_search() 后全部可搜。
    let store = SqliteStore::open_in_memory().await?;
    for i in 0..1200usize {
        store
            .save_session(&sample_session(
                &format!("bulk-{i}"),
                &format!("BULK_TITLE_{i}"),
                "/tmp",
                i as i64,
                false,
            ))
            .await?;
    }
    store.flush_search().await;
    for tail in [0, 500, 1024, 1199] {
        let hits = store
            .search_sessions(&format!("BULK_TITLE_{tail}"), false, Some(5))
            .await?;
        assert!(
            hits.iter().any(|h| h.session_id == format!("bulk-{tail}")),
            "队列溢出后尾部会话 bulk-{tail} 必须可搜"
        );
    }

    // 读取错误不能跳行推进回填进度，修复数据后从未确认的文档恢复。
    let dir = TempDir::new("fts-corrupt-backfill")?;
    let s1 = SqliteStore::open(dir.path()).await?;
    s1.save_session(&sample_session("s-bf", "回填会话", "/tmp", 10, false))
        .await?;
    s1.append_event(
        Some("s-bf"),
        Event::UserMessage {
            text: "HEALTHY_BEFORE_BLOB".into(),
            images: vec![],
            send_key: None,
        },
    )
    .await?;
    sqlx::query(
        "INSERT INTO events (ts, session_id, event_type, payload_json) \
         VALUES (2, 's-bf', 'user_message', X'DEADBEEF')",
    )
    .execute(&s1.pool)
    .await
    .map_err(query_err)?;
    s1.append_event(
        Some("s-bf"),
        Event::UserMessage {
            text: "HEALTHY_AFTER_BLOB".into(),
            images: vec![],
            send_key: None,
        },
    )
    .await?;
    s1.shutdown_search().await;

    sqlx::query("DELETE FROM session_search_fts")
        .execute(&s1.pool)
        .await
        .map_err(query_err)?;
    sqlx::query("DELETE FROM session_search_docs")
        .execute(&s1.pool)
        .await
        .map_err(query_err)?;
    sqlx::query("DELETE FROM meta WHERE key IN (?1, ?2)")
        .bind(BACKFILL_DONE_KEY)
        .bind(BACKFILL_CURSOR_KEY)
        .execute(&s1.pool)
        .await
        .map_err(query_err)?;
    sqlx::query("INSERT INTO meta (key, value) VALUES (?1, X'FFFF')")
        .bind(BACKFILL_DONE_KEY)
        .execute(&s1.pool)
        .await
        .map_err(query_err)?;
    s1.set_meta(BACKFILL_CURSOR_KEY, &i64::MAX.to_string())
        .await?;
    assert!(super::search_pending::resume(&s1.pool).await.is_err());
    sqlx::query("UPDATE events SET payload_json=? WHERE typeof(payload_json)='blob'")
        .bind(r#"{"type":"user_message","text":"已修复","images":[]}"#)
        .execute(&s1.pool)
        .await
        .map_err(query_err)?;
    assert!(s1.get_meta(BACKFILL_DONE_KEY).await.is_err());
    s1.set_meta(BACKFILL_DONE_KEY, "0").await?;
    s1.close().await;
    let reopened = SqliteStore::open(dir.path()).await?;
    reopened.wait_search_backfill().await;
    assert_eq!(
        reopened
            .search_sessions("HEALTHY_BEFORE_BLOB", false, Some(5))
            .await?
            .len(),
        1
    );
    assert_eq!(
        reopened
            .search_sessions("HEALTHY_AFTER_BLOB", false, Some(5))
            .await?
            .len(),
        1
    );
    reopened.shutdown_search().await;
    Ok(())
}

#[tokio::test]
async fn fts_meta_write_failure_evicts_cache_and_retries_same_title() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    sqlx::query(
        "CREATE TRIGGER fail_fts_insert BEFORE INSERT ON session_search_docs \
         BEGIN SELECT RAISE(ABORT, 'simulated busy'); END",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;

    let s = sample_session("s-retry", "RETRY_SAME_TITLE", "/tmp", 10, false);
    store.save_session(&s).await?;
    store.flush_search().await;
    assert!(
        store
            .search_sessions("RETRY_SAME_TITLE", false, Some(5))
            .await?
            .is_empty()
    );

    sqlx::query("DROP TRIGGER fail_fts_insert")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    // V50-712: 同标题再次 save_session 不得被脏缓存拦截。
    store.save_session(&s).await?;
    assert_eq!(
        store
            .search_sessions("RETRY_SAME_TITLE", false, Some(5))
            .await?
            .len(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn fts_backfill_preserves_dirty_flags_on_sqlite_busy_and_recovers() -> Result<(), StoreError>
{
    use super::search_backfill::step_backfill_chunk;
    use super::search_flags::{RescanOutcome, WorkerFlags, run_inprocess_rescan_outcome};

    let store = SqliteStore::open_in_memory().await?;
    store
        .save_session(&sample_session("s-busy", "BUSY_SESSION", "/tmp", 10, false))
        .await?;
    store
        .append_event(
            Some("s-busy"),
            Event::UserMessage {
                text: "DROPPED_EVENT_NEED_RESCAN".into(),
                images: vec![],
                send_key: None,
            },
        )
        .await?;
    store.shutdown_search().await;
    sqlx::query("DELETE FROM session_search_fts")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    sqlx::query("DELETE FROM session_search_docs")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    sqlx::query("DELETE FROM meta WHERE key IN (?1, ?2)")
        .bind(BACKFILL_DONE_KEY)
        .bind(BACKFILL_CURSOR_KEY)
        .execute(&store.pool)
        .await
        .map_err(query_err)?;

    // 模拟 step_backfill_chunk 写入 meta 完成标记时遭遇瞬态 SQLITE_BUSY / ABORT。
    sqlx::query(
        "CREATE TRIGGER fail_meta_done BEFORE INSERT ON meta \
         WHEN NEW.key = 'fts_backfill_v2_done' \
         BEGIN SELECT RAISE(ABORT, 'SQLITE_BUSY simulated'); END",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;

    let flags = WorkerFlags::new(false);
    flags.mark_events_dirty();
    let RescanOutcome::Started(mut state) = run_inprocess_rescan_outcome(&store.pool, &flags).await
    else {
        panic!("expected rescan state");
    };
    assert!(flags.events_dropped());
    assert!(flags.needs_inprocess_rescan());
    assert!(flags.needs_backfill_reset());

    // 第一次推进失败：绝不能清除三个脏标记，也不得写入 done=1，且游标不前移。
    let err = step_backfill_chunk(&store.pool, &mut state, &flags).await;
    assert!(err.is_err());
    assert_eq!(state.cursor, -1);
    assert!(flags.events_dropped());
    assert!(flags.needs_inprocess_rescan());
    assert!(flags.needs_backfill_reset());
    assert_ne!(
        store.get_meta(BACKFILL_DONE_KEY).await?.as_deref(),
        Some("1")
    );

    // 模拟瞬态锁消失后重试：必须补齐丢失事件、写入 done=1 并在此之后清除三个脏标记。
    sqlx::query("DROP TRIGGER fail_meta_done")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    let RescanOutcome::Started(mut retry_state) =
        run_inprocess_rescan_outcome(&store.pool, &flags).await
    else {
        panic!("expected retry rescan state");
    };
    assert!(step_backfill_chunk(&store.pool, &mut retry_state, &flags).await?);
    assert!(!flags.events_dropped());
    assert!(!flags.needs_inprocess_rescan());
    assert!(!flags.needs_backfill_reset());
    assert_eq!(
        store.get_meta(BACKFILL_DONE_KEY).await?.as_deref(),
        Some("1")
    );
    assert_eq!(
        store
            .search_sessions("DROPPED_EVENT_NEED_RESCAN", false, Some(5))
            .await?
            .len(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn fts_handles_seq_zero_delete_session_and_over_32_dedup_multidoc_kana()
-> Result<(), StoreError> {
    use super::search_backfill::{handle_job, init_backfill, step_backfill_chunk};
    use super::search_flags::WorkerFlags;
    use super::search_tokens::build_fts_query_parts;
    use super::search_worker::SearchJob;

    // 1. 截断 32 子句前先去重：35 个重复词后接新词不应挤进 extra_terms。
    let mut dup_q = vec!["dup"; 35];
    dup_q.push("tail");
    let (_, extra) = build_fts_query_parts(&dup_q.join(" ")).expect("query parts");
    assert!(extra.is_empty(), "去重后仅 2 子句不应溢出: {extra:?}");

    // 2. seq=0 事件在回填中不得被游标 0 漏索，DeleteSession 同步从 top_ids 移除。
    let store = SqliteStore::open_in_memory().await?;
    for (id, title, ts) in [("s0", "SEQ_ZERO", 1), ("s-del", "DEL_ME", 2)] {
        store
            .save_session(&sample_session(id, title, "/tmp", ts, false))
            .await?;
    }
    store.shutdown_search().await;
    sqlx::query("DELETE FROM meta WHERE key IN (?1, ?2)")
        .bind(BACKFILL_DONE_KEY)
        .bind(BACKFILL_CURSOR_KEY)
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    let ev_json = serde_json::to_string(&Event::UserMessage {
        text: "AT_SEQ_ZERO_TOKEN".into(),
        images: vec![],
        send_key: None,
    })
    .map_err(super::codec::codec_err)?;
    sqlx::query("INSERT INTO events (seq, ts, session_id, event_type, payload_json) VALUES (0, 1, 's0', 'user_message', ?)")
        .bind(ev_json)
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    let (flags, mut pending, mut deferred) = (
        WorkerFlags::new(false),
        std::collections::HashSet::new(),
        Vec::new(),
    );
    let cache = std::sync::Mutex::new(std::collections::HashMap::new());
    let mut state_opt = init_backfill(&store.pool).await?;
    let del_job = SearchJob::DeleteSession("s-del".into());
    handle_job(
        &store.pool,
        del_job,
        &mut state_opt,
        &mut deferred,
        (
            &cache,
            &std::sync::Mutex::new(std::collections::HashSet::new()),
        ),
        &mut pending,
        &flags,
    )
    .await;
    let mut state = state_opt.expect("backfill state");
    assert!(!state.top_ids.contains("s-del"));
    assert!(step_backfill_chunk(&store.pool, &mut state, &flags).await?);
    assert_eq!(
        store
            .search_sessions("AT_SEQ_ZERO_TOKEN", false, Some(5))
            .await?
            .len(),
        1
    );

    // 3. >32 子句跨文档检索：高分文档缺失第 33 词（含 NFD 假名/拉丁音标）时，低分完整文档仍须命中。
    let partial_doc = (0..32)
        .map(|i| format!("k{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let (full_doc, query) = (
        format!("{partial_doc} か\u{3099} café"),
        format!("{partial_doc} が cafe\u{0301}"),
    );
    store
        .save_session(&sample_session("s-multi", &partial_doc, "/tmp", 3, false))
        .await?;
    let mut tx = store
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    upsert_doc_tx(&mut tx, "s-multi", "msg:1", &partial_doc).await?;
    upsert_doc_tx(&mut tx, "s-multi", "msg:2", &full_doc).await?;
    tx.commit().await.map_err(query_err)?;
    let hits = store.search_sessions(&query, false, Some(5)).await?;
    assert_eq!((hits.len(), hits[0].session_id.as_str()), (1, "s-multi"));
    Ok(())
}

/// 索引还没来得及处理时改标题，保存不能因为待索引登记重复而失败。
#[tokio::test]
async fn renaming_before_index_catches_up_still_saves() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    store.shutdown_search().await;
    let mut s = sample_session("s-rename", "旧标题", "/work", 10, false);
    store.save_session(&s).await?;
    s.title = "新标题".into();
    store.save_session(&s).await?;
    assert_eq!(store.list_sessions(true).await?[0].title, "新标题");
    Ok(())
}

/// 老库里已有的触发器不会被 `IF NOT EXISTS` 覆盖，升级后打开必须换成当前定义。
#[tokio::test]
async fn upgraded_database_replaces_outdated_search_triggers() -> Result<(), StoreError> {
    let dir = TempDir::new("search-triggers")?;
    let mut s = sample_session("s-old", "旧标题", "/work", 10, false);
    let old = SqliteStore::open(dir.path()).await?;
    old.shutdown_search().await;
    old.save_session(&s).await?;
    old.close().await;
    let raw = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(dir.path().join("mesh.db")),
    )
    .await
    .map_err(query_err)?;
    for ddl in [
        "DROP TRIGGER search_change",
        "CREATE TRIGGER search_change AFTER UPDATE OF title,cwd,parent_id ON sessions
          BEGIN INSERT OR IGNORE INTO search_pending VALUES(new.id,'meta'); END",
    ] {
        sqlx::query(ddl).execute(&raw).await.map_err(query_err)?;
    }
    raw.close().await;

    let store = SqliteStore::open(dir.path()).await?;
    store.shutdown_search().await;
    sqlx::query("INSERT OR IGNORE INTO search_pending VALUES('s-old','meta')")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    s.title = "新标题".into();
    store.save_session(&s).await?;
    assert_eq!(store.list_sessions(true).await?[0].title, "新标题");
    Ok(())
}
