//! SQLite 持久化：会话、事件序号、Link 凭证哈希与节点元数据。

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{
    CollabTurn, Event, EventEnvelope, ExternalMcpServer, LinkInfo, LinkLevel, Session,
};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

use crate::storage::secrets::{ensure_private_dir, precreate_private_file, tighten_private_file};
use crate::storage::traits::{Store, StoreError, StoredLink};

mod codec;
mod collab;
mod collab_lifecycle;
mod links;
mod telemetry_migration;

use codec::{
    EventRow, SCHEMA, SESSION_COLS, SessionRow, as_i64, as_u64, codec_err, like_pattern, query_err,
};

/// 基于 SQLite 的存储实现。
pub struct SqliteStore {
    pool: SqlitePool,
}

impl SqliteStore {
    /// 打开数据目录下的 `mesh.db`，强制收紧目录与数据库文件权限（`0o700`/`0o600`），开启 WAL 并幂等建表。
    pub async fn open(data_dir: &Path) -> Result<Self, StoreError> {
        ensure_private_dir(data_dir)?;
        let db_path = data_dir.join("mesh.db");
        precreate_private_file(&db_path)?;
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_millis(5000));
        let store = Self::connect(options, false).await?;
        tighten_private_file(&db_path)?;
        tighten_private_file(&data_dir.join("mesh.db-wal"))?;
        tighten_private_file(&data_dir.join("mesh.db-shm"))?;
        Ok(store)
    }

    /// 单连接内存库，供单元测试快速往返。
    pub async fn open_in_memory() -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")
            .map_err(|err| StoreError::Init(err.to_string()))?;
        Self::connect(options, true).await
    }

    async fn connect(options: SqliteConnectOptions, memory: bool) -> Result<Self, StoreError> {
        let mut pool = SqlitePoolOptions::new();
        if memory {
            pool = pool.max_connections(1);
        }
        let pool = pool
            .connect_with(options)
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
        for stmt in SCHEMA {
            sqlx::query(stmt)
                .execute(&pool)
                .await
                .map_err(|err| StoreError::Init(err.to_string()))?;
        }
        // 幂等补齐新增列并迁移旧版已归档协作记录，平滑兼容旧版 mesh.db。
        codec::migrate_legacy_sessions(&pool).await?;
        telemetry_migration::run(&pool).await?;
        collab_lifecycle::migrate_legacy_archived(&pool).await?;
        Ok(Self { pool })
    }
}

#[async_trait]
impl Store for SqliteStore {
    async fn get_meta(&self, key: &str) -> Result<Option<String>, StoreError> {
        let row: Option<(String,)> = sqlx::query_as("SELECT value FROM meta WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(row.map(|item| item.0))
    }

    async fn set_meta(&self, key: &str, value: &str) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO meta (key, value) VALUES (?, ?) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await
        .map_err(query_err)?;
        Ok(())
    }

    async fn set_meta_batch(&self, pairs: &[(&str, &str)]) -> Result<(), StoreError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        for (key, value) in pairs {
            sqlx::query(
                "INSERT INTO meta (key, value) VALUES (?, ?) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .bind(key)
            .bind(value)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
        }
        tx.commit().await.map_err(query_err)?;
        Ok(())
    }

    async fn save_session(&self, session: &Session) -> Result<(), StoreError> {
        codec::write_session(&self.pool, session).await
    }

    async fn save_session_events(
        &self,
        session: &Session,
        events: Vec<Event>,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        codec::write_session(&mut *tx, session).await?;
        let mut envelopes = Vec::with_capacity(events.len());
        for event in events {
            envelopes.push(codec::write_event(&mut *tx, Some(&session.id), event).await?);
        }
        tx.commit().await.map_err(query_err)?;
        Ok(envelopes)
    }

    async fn get_session(&self, session_id: &str) -> Result<Option<Session>, StoreError> {
        let sql = format!("SELECT {SESSION_COLS} FROM sessions WHERE id = ?");
        let row: Option<SessionRow> = sqlx::query_as(&sql)
            .bind(session_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(query_err)?;
        row.map(SessionRow::into_session).transpose()
    }

    async fn list_sessions(
        &self,
        include_archived: bool,
        query: Option<&str>,
    ) -> Result<Vec<Session>, StoreError> {
        let pattern = query.and_then(|text| {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(like_pattern(&trimmed.to_lowercase()))
            }
        });
        let archived_sql = if include_archived {
            String::new()
        } else {
            "archived = 0".to_owned()
        };
        let (sql, bind_pattern) = match (archived_sql.is_empty(), pattern) {
            (true, None) => (
                format!("SELECT {SESSION_COLS} FROM sessions ORDER BY updated_at DESC"),
                None,
            ),
            (false, None) => (
                format!(
                    "SELECT {SESSION_COLS} FROM sessions WHERE {archived_sql} ORDER BY updated_at DESC"
                ),
                None,
            ),
            (true, Some(pattern)) => (
                format!(
                    "SELECT {SESSION_COLS} FROM sessions \
                     WHERE (LOWER(title) LIKE ? ESCAPE '\\' OR LOWER(cwd) LIKE ? ESCAPE '\\') \
                     ORDER BY updated_at DESC"
                ),
                Some(pattern),
            ),
            (false, Some(pattern)) => (
                format!(
                    "SELECT {SESSION_COLS} FROM sessions WHERE {archived_sql} AND \
                     (LOWER(title) LIKE ? ESCAPE '\\' OR LOWER(cwd) LIKE ? ESCAPE '\\') \
                     ORDER BY updated_at DESC"
                ),
                Some(pattern),
            ),
        };
        let rows = if let Some(pattern) = bind_pattern {
            sqlx::query_as::<_, SessionRow>(&sql)
                .bind(&pattern)
                .bind(&pattern)
                .fetch_all(&self.pool)
                .await
                .map_err(query_err)?
        } else {
            sqlx::query_as::<_, SessionRow>(&sql)
                .fetch_all(&self.pool)
                .await
                .map_err(query_err)?
        };
        rows.into_iter().map(SessionRow::into_session).collect()
    }

    async fn reset_busy_sessions(&self, now: i64) -> Result<Vec<String>, StoreError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT id FROM sessions \
             WHERE status IN ('running', 'waiting_approval', 'waiting_question', 'queued')",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(query_err)?;
        if !rows.is_empty() {
            sqlx::query(
                "UPDATE sessions SET status = 'idle', updated_at = ?, \
                    external_id = CASE WHEN handoff_after_seq IS NULL THEN external_id ELSE NULL END, \
                    context_used = CASE WHEN handoff_after_seq IS NULL THEN context_used ELSE NULL END, \
                    handoff_after_seq = CASE WHEN handoff_after_seq IS NULL THEN NULL ELSE 0 END \
                 WHERE status IN ('running', 'waiting_approval', 'waiting_question', 'queued')",
            )
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
        }
        collab_lifecycle::close_running_turns_on_restart(&mut tx, now).await?;
        tx.commit().await.map_err(query_err)?;
        Ok(rows.into_iter().map(|r| r.0).collect())
    }

    async fn list_child_sessions(
        &self,
        parent_id: &str,
        include_archived: bool,
    ) -> Result<Vec<Session>, StoreError> {
        collab::list_child_sessions(&self.pool, parent_id, include_archived).await
    }

    async fn is_auto_continue_paused(&self, session_id: &str) -> Result<bool, StoreError> {
        collab::is_auto_continue_paused(&self.pool, session_id).await
    }

    async fn set_auto_continue_paused(
        &self,
        session_id: &str,
        paused: bool,
    ) -> Result<bool, StoreError> {
        collab::set_auto_continue_paused(&self.pool, session_id, paused).await
    }

    async fn upsert_collab_turn(&self, turn: &CollabTurn) -> Result<CollabTurn, StoreError> {
        collab::upsert_turn(&self.pool, turn).await
    }

    async fn list_collab_turns(
        &self,
        parent_id: &str,
        child_id: Option<&str>,
        unhandled_only: bool,
    ) -> Result<Vec<CollabTurn>, StoreError> {
        collab::list_turns(&self.pool, parent_id, child_id, unhandled_only).await
    }

    async fn mark_collab_turns_handled(
        &self,
        parent_id: &str,
        turn_ids: &[String],
        now: i64,
    ) -> Result<u64, StoreError> {
        collab::mark_turns_handled(&self.pool, parent_id, turn_ids, now).await
    }

    async fn detach_collab_child(
        &self,
        parent_id: &str,
        child_id: &str,
        cutoff_seq: u64,
        now: i64,
    ) -> Result<Session, StoreError> {
        collab_lifecycle::detach_child(&self.pool, parent_id, child_id, cutoff_seq, now).await
    }

    async fn append_event(
        &self,
        session_id: Option<&str>,
        event: Event,
    ) -> Result<EventEnvelope, StoreError> {
        codec::write_event(&self.pool, session_id, event).await
    }

    async fn list_events_since(
        &self,
        since_seq: u64,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let since = as_i64(since_seq, "since_seq")?;
        let rows: Vec<EventRow> = sqlx::query_as(
            "SELECT seq, ts, session_id, payload_json FROM events \
             WHERE seq > ? ORDER BY seq ASC LIMIT ?",
        )
        .bind(since)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(query_err)?;
        rows.into_iter().map(EventRow::into_envelope).collect()
    }

    async fn list_session_events_before(
        &self,
        session_id: &str,
        before_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let rows: Vec<EventRow> = match before_seq {
            Some(cursor) => sqlx::query_as(
                "SELECT seq, ts, session_id, payload_json FROM ( \
                    SELECT seq, ts, session_id, payload_json FROM events \
                    WHERE session_id = ? AND seq < ? ORDER BY seq DESC LIMIT ? \
                 ) ORDER BY seq ASC",
            )
            .bind(session_id)
            .bind(as_i64(cursor, "before_seq")?)
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await
            .map_err(query_err)?,
            None => sqlx::query_as(
                "SELECT seq, ts, session_id, payload_json FROM ( \
                    SELECT seq, ts, session_id, payload_json FROM events \
                    WHERE session_id = ? ORDER BY seq DESC LIMIT ? \
                 ) ORDER BY seq ASC",
            )
            .bind(session_id)
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await
            .map_err(query_err)?,
        };
        rows.into_iter().map(EventRow::into_envelope).collect()
    }

    async fn list_session_events_range(
        &self,
        session_id: &str,
        start_seq: Option<u64>,
        end_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        collab::list_events_range(&self.pool, session_id, start_seq, end_seq, limit).await
    }

    async fn history_receipt(
        &self,
        recipient: &str,
        seq: u64,
    ) -> Result<Option<EventEnvelope>, StoreError> {
        let row: Option<EventRow> = sqlx::query_as(
            "SELECT seq, ts, session_id, payload_json FROM events
             WHERE session_id = ?1 AND seq = ?2 AND event_type = 'approval_resolved'
             AND NOT EXISTS (SELECT 1 FROM events WHERE session_id = ?1
               AND seq > ?2 AND event_type = 'session_cleared')",
        )
        .bind(recipient)
        .bind(as_i64(seq, "seq")?)
        .fetch_optional(&self.pool)
        .await
        .map_err(query_err)?;
        row.map(EventRow::into_envelope).transpose()
    }

    async fn snapshot_dialogue(
        &self,
        session_id: &str,
        cutoff: u64,
        before: u64,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        // UserMessage 也用于后台唤醒。其紧随的 TurnStarted 必须已在授权前落盘并且是聊天轮次。
        // 用固定的 cutoff 计算清屏下界，不能用客户端传来的翻页游标绕过它。
        let rows: Vec<EventRow> = sqlx::query_as(
            r#"SELECT e.seq, e.ts, e.session_id, json_remove(e.payload_json, '$.images') AS payload_json
            FROM events e WHERE e.session_id = ?1 AND e.seq < MIN(?2, ?3)
            AND e.seq > COALESCE((SELECT MAX(seq) FROM events WHERE session_id = ?1
                AND event_type = 'session_cleared' AND seq < ?2), 0)
            AND (e.event_type IN ('text_delta', 'user_steered')
              OR (e.event_type = 'question_resolved' AND json_extract(e.payload_json, '$.resolved_by') = 'human')
              OR (e.event_type = 'user_message' AND (
                SELECT CASE WHEN t.event_type='turn_started' THEN COALESCE(json_extract(t.payload_json, '$.kind'), 'chat') END FROM events t
                WHERE t.session_id = ?1 AND t.seq > e.seq AND t.seq < ?2
                AND t.event_type IN ('turn_started', 'user_message') ORDER BY t.seq LIMIT 1
              ) = 'chat'))
            ORDER BY e.seq DESC LIMIT ?4"#,
        )
        .bind(session_id)
        .bind(as_i64(cutoff, "cutoff")?)
        .bind(as_i64(before, "before")?)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(query_err)?;
        rows.into_iter().map(EventRow::into_envelope).collect()
    }

    async fn latest_seq(&self) -> Result<u64, StoreError> {
        let row: (i64,) = sqlx::query_as("SELECT COALESCE(MAX(seq), 0) FROM events")
            .fetch_one(&self.pool)
            .await
            .map_err(query_err)?;
        as_u64(row.0, "seq")
    }

    async fn list_session_telemetry_events(
        &self,
        session_id: &str,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let rows: Vec<EventRow> = sqlx::query_as(
            "SELECT seq, ts, session_id, payload_json FROM events \
             WHERE session_id = ? \
               AND event_type IN ('turn_finished', 'context_updated', 'session_cleared', 'agent_switched') \
             ORDER BY seq ASC",
        )
        .bind(session_id)
        .fetch_all(&self.pool)
        .await
        .map_err(query_err)?;
        rows.into_iter().map(EventRow::into_envelope).collect()
    }

    async fn last_cost_counter(
        &self,
        session_id: &str,
        external_id: &str,
    ) -> Result<Option<u64>, StoreError> {
        let counter: Option<i64> = sqlx::query_scalar(
            "SELECT json_extract(payload_json, '$.usage.cost_counter_usd_micros') FROM events \
             WHERE session_id = ? AND event_type = 'turn_finished' \
               AND json_extract(payload_json, '$.external_id') = ? \
               AND json_type(payload_json, '$.usage.cost_counter_usd_micros') = 'integer' \
             ORDER BY seq DESC LIMIT 1",
        )
        .bind(session_id)
        .bind(external_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(query_err)?;
        counter
            .map(|value| as_u64(value, "cost_counter"))
            .transpose()
    }

    async fn save_link(&self, link: &StoredLink) -> Result<(), StoreError> {
        links::save(&self.pool, link).await
    }

    async fn get_link(&self, link_id: &str) -> Result<Option<LinkInfo>, StoreError> {
        links::get(&self.pool, link_id).await
    }

    async fn find_link_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<StoredLink>, StoreError> {
        links::find_by_token_hash(&self.pool, token_hash).await
    }

    async fn list_links(&self) -> Result<Vec<LinkInfo>, StoreError> {
        links::list(&self.pool).await
    }

    async fn touch_link(&self, link_id: &str, seen_at: i64) -> Result<(), StoreError> {
        links::touch(&self.pool, link_id, seen_at).await
    }

    async fn rename_link(&self, link_id: &str, name: &str) -> Result<bool, StoreError> {
        links::rename(&self.pool, link_id, name).await
    }

    async fn update_link_level(&self, link_id: &str, level: LinkLevel) -> Result<bool, StoreError> {
        links::update_level(&self.pool, link_id, level).await
    }

    async fn delete_link(&self, link_id: &str) -> Result<bool, StoreError> {
        links::delete(&self.pool, link_id).await
    }

    async fn list_external_mcps(&self) -> Result<Vec<ExternalMcpServer>, StoreError> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT payload_json FROM external_mcps ORDER BY name ASC")
                .fetch_all(&self.pool)
                .await
                .map_err(query_err)?;
        rows.into_iter()
            .map(|row| serde_json::from_str(&row.0).map_err(codec_err))
            .collect()
    }

    async fn save_external_mcp(&self, mcp: &ExternalMcpServer) -> Result<(), StoreError> {
        let payload = serde_json::to_string(mcp).map_err(codec_err)?;
        sqlx::query(
            "INSERT INTO external_mcps (name, payload_json) VALUES (?, ?) \
             ON CONFLICT(name) DO UPDATE SET payload_json = excluded.payload_json",
        )
        .bind(&mcp.name)
        .bind(payload)
        .execute(&self.pool)
        .await
        .map_err(query_err)?;
        Ok(())
    }

    async fn delete_external_mcp(&self, name: &str) -> Result<bool, StoreError> {
        let res = sqlx::query("DELETE FROM external_mcps WHERE name = ?")
            .bind(name)
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(res.rows_affected() > 0)
    }
}

#[cfg(test)]
mod collab_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod legacy_grants_tests {
    use super::*;

    #[tokio::test]
    async fn legacy_workspace_file_grants_table_is_ignored_and_preserved() -> Result<(), StoreError>
    {
        let fresh = SqliteStore::open_in_memory().await?;
        let created: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'workspace_file_grants'",
        )
        .fetch_one(&fresh.pool)
        .await
        .map_err(query_err)?;
        assert_eq!(created, 0);

        let dir = std::env::temp_dir().join(format!("meshagent-grants-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|err| StoreError::Init(err.to_string()))?;
        let opts = SqliteConnectOptions::new()
            .filename(dir.join("mesh.db"))
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
        for sql in [
            "CREATE TABLE workspace_file_grants (session_id TEXT NOT NULL, path TEXT NOT NULL, PRIMARY KEY (session_id, path))",
            "INSERT INTO workspace_file_grants (session_id, path) VALUES ('s1', '/tmp/fixture.txt')",
        ] {
            sqlx::query(sql).execute(&pool).await.map_err(query_err)?;
        }
        pool.close().await;

        let reopened = SqliteStore::open(&dir).await?;
        let left: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM workspace_file_grants WHERE session_id = 's1' AND path = '/tmp/fixture.txt'",
        )
        .fetch_one(&reopened.pool)
        .await
        .map_err(query_err)?;
        assert_eq!(left, 1);
        drop(reopened);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
