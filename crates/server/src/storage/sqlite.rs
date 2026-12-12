//! SQLite 持久化：会话、事件序号、Link 凭证哈希与节点元数据。

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{Event, EventEnvelope, ExternalMcpServer, LinkInfo, LinkLevel, Session};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

use crate::storage::secrets::{ensure_private_dir, precreate_private_file, tighten_private_file};
use crate::storage::traits::{Store, StoreError, StoredLink};

mod codec;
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
        // 幂等补齐第 4 期新增列，平滑兼容旧版 mesh.db。
        let cols: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as("PRAGMA table_info(sessions)")
                .fetch_all(&pool)
                .await
                .map_err(|err| StoreError::Init(err.to_string()))?;
        if !cols.iter().any(|c| c.1 == "roster_json") {
            sqlx::query("ALTER TABLE sessions ADD COLUMN roster_json TEXT")
                .execute(&pool)
                .await
                .map_err(|err| StoreError::Init(err.to_string()))?;
        }
        if !cols.iter().any(|c| c.1 == "worktree_base_branch") {
            sqlx::query("ALTER TABLE sessions ADD COLUMN worktree_base_branch TEXT")
                .execute(&pool)
                .await
                .map_err(|err| StoreError::Init(err.to_string()))?;
        }
        if !cols.iter().any(|c| c.1 == "pinned_at") {
            sqlx::query("ALTER TABLE sessions ADD COLUMN pinned_at INTEGER")
                .execute(&pool)
                .await
                .map_err(|err| StoreError::Init(err.to_string()))?;
        }
        if !cols.iter().any(|c| c.1 == "unread") {
            sqlx::query("ALTER TABLE sessions ADD COLUMN unread INTEGER NOT NULL DEFAULT 0")
                .execute(&pool)
                .await
                .map_err(|err| StoreError::Init(err.to_string()))?;
        }
        if !cols.iter().any(|c| c.1 == "context_tier") {
            sqlx::query("ALTER TABLE sessions ADD COLUMN context_tier TEXT")
                .execute(&pool)
                .await
                .map_err(|err| StoreError::Init(err.to_string()))?;
        }
        if !cols.iter().any(|c| c.1 == "agent_profiles_json") {
            sqlx::query("ALTER TABLE sessions ADD COLUMN agent_profiles_json TEXT")
                .execute(&pool)
                .await
                .map_err(query_err)?;
        }
        if !cols.iter().any(|c| c.1 == "handoff_after_seq") {
            let mut tx = pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(query_err)?;
            sqlx::query("ALTER TABLE sessions ADD COLUMN handoff_after_seq INTEGER")
                .execute(&mut *tx)
                .await
                .map_err(query_err)?;
            sqlx::query(
                "UPDATE sessions AS s SET handoff_after_seq = 0 WHERE (
                    SELECT e.event_type FROM events e WHERE e.session_id = s.id
                    AND (e.event_type IN ('agent_switched', 'session_cleared')
                        OR (e.event_type = 'turn_finished' AND json_extract(e.payload_json, '$.ok')))
                    ORDER BY e.seq DESC LIMIT 1
                 ) = 'agent_switched'",
            )
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
            tx.commit().await.map_err(query_err)?;
        }
        if cols.iter().any(|c| c.1 == "side_of") {
            let _ = sqlx::query("DROP INDEX IF EXISTS idx_sessions_active_side_of")
                .execute(&pool)
                .await;
            let _ = sqlx::query("UPDATE sessions SET archived = 1 WHERE side_of IS NOT NULL")
                .execute(&pool)
                .await;
        }
        telemetry_migration::run(&pool).await?;
        Ok(Self { pool })
    }
}

#[async_trait]
impl Store for SqliteStore {
    async fn is_workspace_file_shared(
        &self,
        session_id: &str,
        path: &str,
    ) -> Result<bool, StoreError> {
        let found: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM workspace_file_grants WHERE session_id = ? AND path = ?)",
        )
        .bind(session_id)
        .bind(path)
        .fetch_one(&self.pool)
        .await
        .map_err(query_err)?;
        Ok(found != 0)
    }

    async fn set_workspace_file_shared(
        &self,
        session_id: &str,
        path: &str,
        shared: bool,
    ) -> Result<(), StoreError> {
        let sql = if shared {
            "INSERT OR IGNORE INTO workspace_file_grants (session_id, path) VALUES (?, ?)"
        } else {
            "DELETE FROM workspace_file_grants WHERE session_id = ? AND path = ?"
        };
        sqlx::query(sql)
            .bind(session_id)
            .bind(path)
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(())
    }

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
        tx.commit().await.map_err(query_err)?;
        Ok(rows.into_iter().map(|r| r.0).collect())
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

    async fn list_turn_events_since(
        &self,
        since_ts: i64,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let rows: Vec<EventRow> = sqlx::query_as(
            "SELECT seq, ts, session_id, payload_json FROM events \
             WHERE event_type = 'turn_finished' AND ts >= ?",
        )
        .bind(since_ts)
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
mod tests;
