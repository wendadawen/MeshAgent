//! 全文搜索索引容错、队列溢出自愈、分词归一化、Links 唯一约束与级联删除单测。

use mesh_protocol::{CollabTurnStatus, Event, ExternalMcpServer, LinkInfo};

use super::codec::query_err;
use super::search::{BACKFILL_CURSOR_KEY, BACKFILL_DONE_KEY, ensure_search_fts, upsert_doc_tx};
use super::test_support::{TempDir, sample_session, sample_turn};
use super::*;
use crate::storage::StoredLink;

#[tokio::test]
async fn unicode_case_fold_in_list_sessions_and_external_mcps_and_link_errors()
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
    assert_eq!(store.list_sessions(false, Some("café")).await?.len(), 1);
    assert_eq!(store.list_sessions(false, Some("über")).await?.len(), 1);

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
    store.save_external_mcp(&mcp1).await?;
    assert!(matches!(
        store.save_external_mcp(&mcp2).await,
        Err(StoreError::Conflict(_))
    ));

    // V50-967: 重复 token_hash 返回 Conflict；列类型损坏按 Ok(None) 容错。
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
    assert!(store.get_link("l1").await?.is_none());
    assert!(store.find_link_by_token_hash("dup-hash").await?.is_none());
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

    // V50-957 + V50-958 + V50-959: 损坏 cursor=i64::MAX、done=BLOB、payload_json=BLOB 时仍回填健康事件。
    let dir = TempDir::new("fts-corrupt-backfill")?;
    let s1 = SqliteStore::open(dir.path()).await?;
    s1.save_session(&sample_session("s-bf", "回填会话", "/tmp", 10, false))
        .await?;
    s1.append_event(
        Some("s-bf"),
        Event::UserMessage {
            text: "HEALTHY_BEFORE_BLOB".into(),
            images: vec![],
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
    drop(s1);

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
