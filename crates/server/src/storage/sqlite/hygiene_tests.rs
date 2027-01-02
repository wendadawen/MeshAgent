use super::*;
use crate::storage::sqlite::test_support::{TempDir, sample_session};
use mesh_protocol::Event;
use sqlx::sqlite::SqliteConnectOptions;

#[tokio::test]
async fn hygiene_purges_invalid_provider_sessions_and_orphans_only() -> Result<(), StoreError> {
    let dir = TempDir::new("hygiene-only-once")?;
    let store = SqliteStore::open(dir.path()).await?;
    let valid = sample_session("valid-1", "保留会话", "/tmp/work", 100, false);
    store.save_session(&valid).await?;
    store
        .append_event(
            Some("valid-1"),
            Event::TextDelta {
                text: "keep-me".into(),
            },
        )
        .await?;
    store.flush_search().await;

    // 注入历史已移除厂商（如 cursor）的僵尸会话以及关联 events / collab_turns / FTS 记录。
    sqlx::query(
            "INSERT INTO sessions (id, title, provider, model, cwd, permission, status, \
             archived, unread, context_limit, created_at, updated_at) \
             VALUES ('zombie-1', '旧 Cursor 会话', 'cursor', 'cursor-old', '/tmp/z', 'auto', 'idle', \
             0, 0, 0, 10, 20)",
        )
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    sqlx::query(
        "INSERT INTO collab_turns (turn_id, parent_id, child_id, round, status, created_at) \
             VALUES ('turn-z1', 'valid-1', 'zombie-1', 1, 'done', 101)",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    sqlx::query(
        "INSERT INTO session_search_docs (session_id, source_key) VALUES ('zombie-1', 'meta')",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    let doc_id: i64 =
        sqlx::query_scalar("SELECT doc_id FROM session_search_docs WHERE session_id = 'zombie-1'")
            .fetch_one(&store.pool)
            .await
            .map_err(query_err)?;
    sqlx::query(
        "INSERT INTO session_search_fts (rowid, session_id, source_key, raw_text, tokens) \
             VALUES (?, 'zombie-1', 'meta', 'old cursor', 'old cursor')",
    )
    .bind(doc_id)
    .execute(&store.pool)
    .await
    .map_err(query_err)?;

    sqlx::query("DELETE FROM meta WHERE key='event_contract'")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    store.close().await;
    let store = SqliteStore::open(dir.path()).await?;
    assert_eq!(
        store.get_meta("event_contract").await?.as_deref(),
        Some("1")
    );

    // 验证僵尸行及所有关联孤儿均已清除。
    let zombie_sessions: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE id = 'zombie-1'")
            .fetch_one(&store.pool)
            .await
            .map_err(query_err)?;
    let zombie_events: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE session_id = 'zombie-1'")
            .fetch_one(&store.pool)
            .await
            .map_err(query_err)?;
    let zombie_turns: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM collab_turns WHERE parent_id = 'zombie-1' OR child_id = 'zombie-1'",
    )
    .fetch_one(&store.pool)
    .await
    .map_err(query_err)?;
    let zombie_docs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM session_search_docs WHERE session_id = 'zombie-1'",
    )
    .fetch_one(&store.pool)
    .await
    .map_err(query_err)?;
    let zombie_fts: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM session_search_fts WHERE session_id = 'zombie-1'")
            .fetch_one(&store.pool)
            .await
            .map_err(query_err)?;
    assert_eq!(
        (
            zombie_sessions,
            zombie_events,
            zombie_turns,
            zombie_docs,
            zombie_fts
        ),
        (0, 0, 0, 0, 0)
    );

    // 有效会话及其事件完好无损。
    assert!(store.get_session("valid-1").await?.is_some());
    let valid_events: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE session_id = 'valid-1'")
            .fetch_one(&store.pool)
            .await
            .map_err(query_err)?;
    assert_eq!(valid_events, 1);
    Ok(())
}

#[tokio::test]
async fn hygiene_runs_automatically_on_open_and_compact_succeeds() -> Result<(), StoreError> {
    let dir = TempDir::new("hygiene-open")?;
    {
        let store = SqliteStore::open(dir.path()).await?;
        let valid = sample_session("keep-1", "有效会话", "/tmp/keep", 50, false);
        store.save_session(&valid).await?;
        sqlx::query(
            "INSERT INTO sessions (id, title, provider, model, cwd, permission, status, \
                 archived, unread, context_limit, created_at, updated_at) \
                 VALUES ('bad-1', '已移除厂商', 'legacy_removed', 'm', '/tmp/bad', 'auto', 'idle', \
                 0, 0, 0, 1, 2)",
        )
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
        sqlx::query(
            "INSERT INTO events (ts, session_id, event_type, payload_json) \
                 VALUES (1, 'bad-1', 'text_delta', '{}')",
        )
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
        sqlx::query("DELETE FROM meta WHERE key='event_contract'")
            .execute(&store.pool)
            .await
            .map_err(query_err)?;
        store.close().await;
    }

    // 重新打开应自动清除 bad-1 及其事件，不保留僵尸行。
    let reopened = SqliteStore::open(dir.path()).await?;
    let bad_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE id = 'bad-1'")
        .fetch_one(&reopened.pool)
        .await
        .map_err(query_err)?;
    let bad_events: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE session_id = 'bad-1'")
            .fetch_one(&reopened.pool)
            .await
            .map_err(query_err)?;
    assert_eq!((bad_count, bad_events), (0, 0));
    assert!(reopened.get_session("keep-1").await?.is_some());

    // 压缩并截断 WAL 必须正常完成。
    reopened.compact().await?;
    reopened.close().await;

    // 校验只读打开不报错。
    let ro_opts = SqliteConnectOptions::new()
        .filename(dir.path().join("mesh.db"))
        .read_only(true);
    let ro_pool = SqlitePool::connect_with(ro_opts).await.map_err(query_err)?;
    let keep_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE id = 'keep-1'")
        .fetch_one(&ro_pool)
        .await
        .map_err(query_err)?;
    assert_eq!(keep_count, 1);
    ro_pool.close().await;
    Ok(())
}

#[tokio::test]
async fn hygiene_detaches_healthy_children_and_prunes_orphan_blobs() -> Result<(), StoreError> {
    let dir = TempDir::new("hygiene-child-blob")?;
    let store = SqliteStore::open(dir.path()).await?;
    let mut child = sample_session("child-ok", "健康子会话", "/tmp/c", 20, false);
    child.parent_id = Some("zombie-parent".into());
    store.save_session(&child).await?;
    sqlx::query(
        "INSERT INTO sessions (id, title, provider, model, cwd, permission, status, \
             archived, unread, context_limit, created_at, updated_at) \
             VALUES ('zombie-parent', '损坏父会话', 'cursor', 'old', '/tmp/p', 'auto', 'idle', \
             0, 0, 0, 10, 15)",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    sqlx::query(
        "INSERT INTO collab_turns (turn_id, parent_id, child_id, round, status, created_at) \
             VALUES ('t-zp', 'zombie-parent', 'child-ok', 1, 'done', 18)",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    let (z_img, _) =
        crate::storage::sqlite::test_support::user_image_event("僵尸图", "z.png", b"zombie-blob");
    let (c_img, _) =
        crate::storage::sqlite::test_support::user_image_event("健康图", "c.png", b"child-blob");
    store.append_event(Some("zombie-parent"), z_img).await?;
    store.append_event(Some("child-ok"), c_img).await?;

    let z_digest = crate::util::sha256_hex(b"zombie-blob");
    let c_digest = crate::util::sha256_hex(b"child-blob");
    let z_path = dir
        .attachments_dir()
        .join(&z_digest[..2])
        .join(format!("{z_digest}.bin"));
    let c_path = dir
        .attachments_dir()
        .join(&c_digest[..2])
        .join(format!("{c_digest}.bin"));
    assert!(z_path.is_file() && c_path.is_file());

    sqlx::query("DELETE FROM meta WHERE key='event_contract'")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    store.close().await;
    let store = SqliteStore::open(dir.path()).await?;
    assert!(z_path.is_file(), "仍可解码的旧厂商会话图片必须保留");
    assert!(
        store
            .get_session("zombie-parent")
            .await?
            .expect("保留归档")
            .archived
    );
    assert_eq!(
        store
            .list_session_events_before("zombie-parent", None, 10)
            .await?
            .len(),
        1
    );
    assert!(c_path.is_file(), "健康子会话附件必须保留");

    // 模拟下次启动恢复：健康子会话因已解除失效 parent_id，不得被误归档。
    let _ = store.reset_busy_sessions(300, &[]).await?;
    let reloaded = store.get_session("child-ok").await?.expect("child exists");
    assert_eq!(reloaded.parent_id, None);
    assert!(!reloaded.archived);
    store.close().await;
    Ok(())
}

#[tokio::test]
async fn compact_yields_to_readers_and_writers_on_incremental_database() -> Result<(), StoreError> {
    let dir = TempDir::new("hygiene-compact")?;
    let store = SqliteStore::open(dir.path()).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("PRAGMA auto_vacuum")
            .fetch_one(&store.pool)
            .await
            .map_err(query_err)?,
        2
    );
    store
        .save_session(&sample_session("s1", "主会话", "/tmp/s1", 1, false))
        .await?;
    let payload = "x".repeat(4096);
    for i in 0..40 {
        store
            .append_event(
                Some("s1"),
                Event::TextDelta {
                    text: format!("{i}:{payload}"),
                },
            )
            .await?;
    }
    sqlx::query("DELETE FROM events WHERE session_id = 's1'")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;

    let ro_opts = SqliteConnectOptions::new()
        .filename(dir.path().join("mesh.db"))
        .read_only(true);
    let ro_pool = SqlitePool::connect_with(ro_opts).await.map_err(query_err)?;
    let mut ro_tx = ro_pool.begin().await.map_err(query_err)?;
    let _cnt: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
        .fetch_one(&mut *ro_tx)
        .await
        .map_err(query_err)?;

    let before = sqlx::query_scalar::<_, i64>("PRAGMA freelist_count")
        .fetch_one(&store.pool)
        .await
        .map_err(query_err)?;
    assert!(before > 0);
    let (result, write) = tokio::join!(
        store.compact(),
        store.append_event(
            Some("s1"),
            Event::TextDelta {
                text: "期间继续写入".into()
            }
        )
    );
    result?;
    let written = write?;
    assert_eq!(
        store.list_events_since(written.seq - 1, 1).await?,
        [written]
    );
    ro_tx.rollback().await.map_err(query_err)?;
    ro_pool.close().await;

    store.compact().await?;
    assert!(
        sqlx::query_scalar::<_, i64>("PRAGMA freelist_count")
            .fetch_one(&store.pool)
            .await
            .map_err(query_err)?
            < before
    );
    let mut chk = store.pool.acquire().await.map_err(query_err)?;
    let _: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master")
        .fetch_one(&mut *chk)
        .await
        .map_err(query_err)?;
    let auto_vacuum: i64 = sqlx::query_scalar("PRAGMA auto_vacuum")
        .fetch_one(&mut *chk)
        .await
        .map_err(query_err)?;
    assert_eq!(auto_vacuum, 2);
    let temp_store: i64 = sqlx::query_scalar("PRAGMA temp_store")
        .fetch_one(&mut *chk)
        .await
        .map_err(query_err)?;
    assert_eq!(temp_store, 1, "temp_store 必须为 FILE (1)");
    drop(chk);
    store.close().await;
    Ok(())
}

#[tokio::test]
async fn compact_does_not_destroy_the_only_in_memory_connection() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    store
        .save_session(&sample_session("keep", "保留", "", 1, false))
        .await?;
    store.shutdown_search().await;
    for sql in [
        "CREATE TABLE scratch(payload BLOB)",
        "INSERT INTO scratch VALUES(zeroblob(524288))",
        "DROP TABLE scratch",
    ] {
        sqlx::query(sql)
            .execute(&store.pool)
            .await
            .map_err(query_err)?;
    }
    assert!(
        sqlx::query_scalar::<_, i64>("PRAGMA freelist_count")
            .fetch_one(&store.pool)
            .await
            .map_err(query_err)?
            > 0
    );
    store.compact().await?;
    assert!(store.session_exists("keep").await?);
    store.close().await;
    Ok(())
}
