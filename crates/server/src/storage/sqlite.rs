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
    EventRow, SCHEMA, SESSION_COLS, SessionRow, UPSERT_SESSION_SQL, as_i64, as_u64, codec_err,
    enum_token, event_type_name, like_pattern, opt_i64, query_err,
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
        let provider = enum_token(&session.provider)?;
        let permission = enum_token(&session.permission)?;
        let status = enum_token(&session.status)?;
        let archived: i64 = if session.archived { 1 } else { 0 };
        let unread: i64 = if session.unread { 1 } else { 0 };
        let fast: i64 = if session.fast { 1 } else { 0 };
        let thinking: i64 = if session.thinking { 1 } else { 0 };
        let cwd = session.cwd.as_deref().unwrap_or("");
        let roster_json = (!session.roster.is_empty())
            .then(|| serde_json::to_string(&session.roster))
            .transpose()
            .map_err(codec_err)?;
        sqlx::query(UPSERT_SESSION_SQL)
            .bind(&session.id)
            .bind(&session.title)
            .bind(provider)
            .bind(&session.model)
            .bind(&session.effort)
            .bind(fast)
            .bind(thinking)
            .bind(&session.context_tier)
            .bind(cwd)
            .bind(permission)
            .bind(status)
            .bind(&session.external_id)
            .bind(&session.parent_id)
            .bind(&session.worktree_branch)
            .bind(&session.worktree_base_branch)
            .bind(&session.roster_row_id)
            .bind(roster_json)
            .bind(archived)
            .bind(unread)
            .bind(session.pinned_at)
            .bind(opt_i64(session.context_used, "context_used")?)
            .bind(as_i64(session.context_limit, "context_limit")?)
            .bind(session.created_at)
            .bind(session.updated_at)
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(())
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
                "UPDATE sessions SET status = 'idle', updated_at = ? \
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
        if matches!(
            event,
            Event::TerminalOutput { .. }
                | Event::TerminalExited { .. }
                | Event::WebScreencastFrame { .. }
                | Event::WebDownloadRequested { .. }
                | Event::WebPreviewFailed { .. }
                | Event::WebTargetsChanged { .. }
                | Event::BgTasksChanged
        ) {
            return Err(StoreError::Codec("瞬态工作区事件禁止写入持久事件流".into()));
        }
        let ts = chrono::Utc::now().timestamp_millis();
        let event_type = event_type_name(&event);
        let payload = serde_json::to_string(&event).map_err(codec_err)?;
        let result = sqlx::query(
            "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES (?, ?, ?, ?)",
        )
        .bind(ts)
        .bind(session_id)
        .bind(event_type)
        .bind(payload)
        .execute(&self.pool)
        .await
        .map_err(query_err)?;
        let seq = as_u64(result.last_insert_rowid(), "seq")?;
        Ok(EventEnvelope {
            seq,
            ts,
            session_id: session_id.map(str::to_owned),
            event,
        })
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
