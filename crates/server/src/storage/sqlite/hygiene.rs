//! SQLite 数据卫生与空间回收：清理无效厂商僵尸会话及其孤儿记录，并支持 WAL 截断与库文件压缩。

use mesh_protocol::ProviderKind;
use sqlx::SqlitePool;

use super::SqliteStore;
use super::codec::query_err;
use crate::storage::StoreError;

/// 当前版本支持的全部有效 Agent 厂商标识（单一真源取自 `ProviderKind::as_str`）。
const VALID_PROVIDERS: [&str; 4] = [
    ProviderKind::Mock.as_str(),
    ProviderKind::Codex.as_str(),
    ProviderKind::Claude.as_str(),
    ProviderKind::Agy.as_str(),
];

/// 编译期穷尽守卫：若 `ProviderKind` 增减变体，此处将强制同步 `VALID_PROVIDERS`。
const fn _assert_provider_list_complete(kind: ProviderKind) {
    match kind {
        ProviderKind::Mock | ProviderKind::Codex | ProviderKind::Claude | ProviderKind::Agy => {}
    }
}

async fn table_exists(conn: &mut sqlx::SqliteConnection, name: &str) -> Result<bool, StoreError> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type IN ('table', 'view') AND name = ?)",
    )
    .bind(name)
    .fetch_one(conn)
    .await
    .map_err(query_err)
}

/// 在单个写事务内清除 `provider` 不属于当前有效 `ProviderKind` 的历史僵尸会话及其孤儿记录。
pub(super) async fn purge_invalid_provider_sessions_pool(
    pool: &SqlitePool,
) -> Result<u64, StoreError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    let stale_ids: Vec<(String,)> =
        sqlx::query_as("SELECT id FROM sessions WHERE provider NOT IN (?, ?, ?, ?)")
            .bind(VALID_PROVIDERS[0])
            .bind(VALID_PROVIDERS[1])
            .bind(VALID_PROVIDERS[2])
            .bind(VALID_PROVIDERS[3])
            .fetch_all(&mut *tx)
            .await
            .map_err(query_err)?;
    if stale_ids.is_empty() {
        tx.commit().await.map_err(query_err)?;
        return Ok(0);
    }

    let has_search_docs = table_exists(&mut tx, "session_search_docs").await?;
    let has_search_fts = has_search_docs && table_exists(&mut tx, "session_search_fts").await?;

    let mut purged: u64 = 0;
    for (id,) in stale_ids {
        // 即使已有删会话级联触发器，显式清理仍可覆盖无触发器的最小表结构并杜绝孤儿行残留。
        sqlx::query("DELETE FROM events WHERE session_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
        sqlx::query("DELETE FROM collab_turns WHERE parent_id = ? OR child_id = ?")
            .bind(&id)
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
        if has_search_fts {
            sqlx::query(
                "DELETE FROM session_search_fts WHERE rowid IN ( \
                     SELECT doc_id FROM session_search_docs WHERE session_id = ? \
                 )",
            )
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
        }
        if has_search_docs {
            sqlx::query("DELETE FROM session_search_docs WHERE session_id = ?")
                .bind(&id)
                .execute(&mut *tx)
                .await
                .map_err(query_err)?;
        }
        let res = sqlx::query("DELETE FROM sessions WHERE id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
        purged = purged.saturating_add(res.rows_affected());
    }
    tx.commit().await.map_err(query_err)?;
    Ok(purged)
}

impl SqliteStore {
    /// 彻底清除 `sessions` 表中 `provider` 不属于当前有效 `ProviderKind` 的历史僵尸行及其孤儿记录。
    pub async fn purge_invalid_provider_sessions(&self) -> Result<u64, StoreError> {
        purge_invalid_provider_sessions_pool(&self.pool).await
    }

    /// 压缩数据库主文件并将 WAL 日志截断归零，真正向操作系统回收空闲页占用的磁盘空间。
    pub async fn compact(&self) -> Result<(), StoreError> {
        sqlx::query("VACUUM")
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::sqlite::test_support::{TempDir, sample_session};
    use mesh_protocol::Event;
    use sqlx::sqlite::SqliteConnectOptions;

    #[tokio::test]
    async fn hygiene_purges_invalid_provider_sessions_and_orphans_only() -> Result<(), StoreError> {
        let store = SqliteStore::open_in_memory().await?;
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
        store
            .append_event(
                Some("zombie-1"),
                Event::TextDelta {
                    text: "stale".into(),
                },
            )
            .await?;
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
        let doc_id: i64 = sqlx::query_scalar(
            "SELECT doc_id FROM session_search_docs WHERE session_id = 'zombie-1'",
        )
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

        let purged = store.purge_invalid_provider_sessions().await?;
        assert_eq!(purged, 1);

        // 再次运行应返回 0。
        assert_eq!(store.purge_invalid_provider_sessions().await?, 0);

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
        let zombie_fts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM session_search_fts WHERE session_id = 'zombie-1'",
        )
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
        let keep_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE id = 'keep-1'")
                .fetch_one(&ro_pool)
                .await
                .map_err(query_err)?;
        assert_eq!(keep_count, 1);
        ro_pool.close().await;
        Ok(())
    }
}
