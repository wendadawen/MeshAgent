//! SQLite 持久化：会话、事件序号、Link 凭证哈希与节点元数据。

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{CollabTurn, Event, EventEnvelope, ExternalMcpServer, LinkInfo, Session};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteSynchronous};

use crate::storage::secrets::{ensure_private_dir, precreate_private_file, tighten_private_file};
use crate::storage::traits::{AgentProfile, Store, StoreError, StoredLink};

mod attachments;
mod codec;
mod collab;
mod links;
mod queries;

use codec::{
    EventRow, SESSION_COLS, SessionRow, as_i64, as_u64, decode_envelopes, like_pattern, query_err,
};

/// 基于 SQLite 的存储实现。
pub struct SqliteStore {
    pool: SqlitePool,
    attachments_dir: Option<PathBuf>,
}

impl SqliteStore {
    /// 退役事件在 LIMIT 前排除。未知或损坏行按原始序号推进游标并补足页长，防止同步误判到底。
    async fn event_page(
        &self,
        session_id: Option<&str>,
        mut start: i64,
        mut end: i64,
        backwards: bool,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let scope = if session_id.is_some() {
            "AND session_id = ?"
        } else {
            ""
        };
        let order = if backwards { "DESC" } else { "ASC" };
        let sql = format!(
            "SELECT seq, ts, session_id, payload_json FROM events \
             WHERE seq BETWEEN ? AND ? {scope} \
             AND event_type NOT IN ('session_cleared', 'native_agents_updated', 'child_archive_failed') \
             ORDER BY seq {order} LIMIT ?"
        );
        let mut page = Vec::new();
        while start <= end && page.len() < limit as usize {
            let remaining = limit as usize - page.len();
            let mut query = sqlx::query_as::<_, EventRow>(&sql).bind(start).bind(end);
            if let Some(id) = session_id {
                query = query.bind(id);
            }
            let rows = query
                .bind(remaining as i64)
                .fetch_all(&self.pool)
                .await
                .map_err(query_err)?;
            let last = rows.last().map(|row| row.seq);
            let exhausted = rows.len() < remaining;
            page.extend(decode_envelopes(rows, self.attachments_dir.as_deref())?);
            if exhausted {
                break;
            }
            match last {
                Some(seq) if backwards => end = seq - 1,
                Some(seq) if seq < end => start = seq + 1,
                _ => break,
            }
        }
        if backwards {
            page.reverse();
        }
        Ok(page)
    }

    /// 打开数据目录下的 `mesh.db`，核验 v4 版本或对空库原子建表，成功后开启 WAL 并收紧文件权限（`0o700`/`0o600`）。
    pub async fn open(data_dir: &Path) -> Result<Self, StoreError> {
        let db_path = data_dir.join("mesh.db");
        let existed = db_path.exists();
        if !existed {
            ensure_private_dir(data_dir)?;
            precreate_private_file(&db_path)?;
        }
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(false)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_millis(5000))
            .pragma("temp_store", "MEMORY")
            .pragma("cache_size", "-16000")
            .pragma("mmap_size", "268435456");
        let attachments_dir = data_dir.join("attachments");
        let store = Self::connect(options, false, Some(attachments_dir)).await?;
        ensure_private_dir(data_dir)?;
        tighten_private_file(&db_path)?;
        tighten_private_file(&data_dir.join("mesh.db-wal"))?;
        tighten_private_file(&data_dir.join("mesh.db-shm"))?;
        Ok(store)
    }

    /// 单连接内存库，供单元测试快速往返。
    pub async fn open_in_memory() -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")
            .map_err(|err| StoreError::Init(err.to_string()))?;
        Self::connect(options, true, None).await
    }

    async fn connect(
        options: SqliteConnectOptions,
        memory: bool,
        attachments_dir: Option<PathBuf>,
    ) -> Result<Self, StoreError> {
        // 单机 SQLite WAL 同时仅允许一路写事务，4 路连接即可打满并发读并避免多实例场景耗尽 macOS 默认 256 FD 软上限。
        let pool = SqlitePoolOptions::new()
            .max_connections(if memory { 1 } else { 4 })
            .connect_with(options)
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
        if let Err(err) = Self::prepare_pool(&pool, memory, attachments_dir.as_deref()).await {
            pool.close().await;
            return Err(err);
        }
        Ok(Self {
            pool,
            attachments_dir,
        })
    }

    async fn prepare_pool(
        pool: &SqlitePool,
        memory: bool,
        attachments_dir: Option<&Path>,
    ) -> Result<(), StoreError> {
        let mut conn = pool
            .acquire()
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
        codec::init_or_verify_schema(&mut conn).await?;
        if !memory {
            let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
                .fetch_one(&mut *conn)
                .await
                .map_err(|err| StoreError::Init(err.to_string()))?;
            if !mode.eq_ignore_ascii_case("wal") {
                let applied: String = sqlx::query_scalar("PRAGMA journal_mode = WAL")
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(|err| StoreError::Init(err.to_string()))?;
                if !applied.eq_ignore_ascii_case("wal") {
                    return Err(StoreError::Init(format!(
                        "无法启用 SQLite WAL 日志模式（当前为 {applied}）"
                    )));
                }
            }
            if let Some(dir) = attachments_dir {
                attachments::migrate_inline_images_once(&mut conn, dir).await?;
            }
        }
        Ok(())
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

    async fn get_agent_profiles(&self, session_id: &str) -> Result<Vec<AgentProfile>, StoreError> {
        queries::get_agent_profiles(&self.pool, session_id).await
    }

    async fn save_session_switch_events(
        &self,
        session: &Session,
        profiles: &[AgentProfile],
        events: Vec<Event>,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        queries::save_session_switch_events(
            &self.pool,
            self.attachments_dir.as_deref(),
            session,
            profiles,
            events,
        )
        .await
    }

    async fn save_session_events_and_resume(
        &self,
        session: &Session,
        events: Vec<Event>,
        clear_auto_continue_paused: bool,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        queries::save_session_events_and_resume(
            &self.pool,
            self.attachments_dir.as_deref(),
            session,
            events,
            clear_auto_continue_paused,
        )
        .await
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
             WHERE status IN ('running', 'waiting_approval')",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(query_err)?;
        if !rows.is_empty() {
            sqlx::query(
                "UPDATE sessions SET status = 'idle', updated_at = ? \
                 WHERE status IN ('running', 'waiting_approval')",
            )
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
        }
        collab::close_running_turns_on_restart(&mut tx, now).await?;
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

    async fn try_pause_auto_continue(&self, session_id: &str) -> Result<bool, StoreError> {
        collab::try_pause_auto_continue(&self.pool, session_id).await
    }

    async fn upsert_collab_turn(&self, turn: &CollabTurn) -> Result<CollabTurn, StoreError> {
        collab::upsert_turn(&self.pool, turn).await
    }

    async fn get_collab_turn(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: Option<&str>,
    ) -> Result<Option<CollabTurn>, StoreError> {
        collab::get_turn(&self.pool, parent_id, child_id, turn_id).await
    }

    async fn next_collab_round(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: &str,
    ) -> Result<Option<u32>, StoreError> {
        collab::next_round(&self.pool, parent_id, child_id, turn_id).await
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
    ) -> Result<Vec<CollabTurn>, StoreError> {
        collab::mark_turns_handled(&self.pool, parent_id, turn_ids, now).await
    }

    async fn close_and_handle_parent_collab_turns(
        &self,
        parent_id: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        collab::close_and_handle_parent_turns(&self.pool, parent_id, now).await
    }

    async fn append_event(
        &self,
        session_id: Option<&str>,
        event: Event,
    ) -> Result<EventEnvelope, StoreError> {
        codec::write_event(
            &self.pool,
            self.attachments_dir.as_deref(),
            session_id,
            event,
        )
        .await
    }

    async fn list_events_since(
        &self,
        since_seq: u64,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let Some(start) = as_i64(since_seq, "since_seq")?.checked_add(1) else {
            return Ok(Vec::new());
        };
        self.event_page(None, start, i64::MAX, false, limit).await
    }

    async fn list_session_events_before(
        &self,
        session_id: &str,
        before_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let end = match before_seq {
            Some(cursor) => as_i64(cursor, "before_seq")? - 1,
            None => i64::MAX,
        };
        self.event_page(Some(session_id), 0, end, true, limit).await
    }

    async fn list_session_events_range(
        &self,
        session_id: &str,
        start_seq: Option<u64>,
        end_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        if limit == 0
            || start_seq
                .zip(end_seq)
                .is_some_and(|(start, end)| start > end)
        {
            return Ok(Vec::new());
        }
        let start = as_i64(start_seq.unwrap_or(0), "start_seq")?;
        let end = codec::opt_i64(end_seq, "end_seq")?.unwrap_or(i64::MAX);
        self.event_page(Some(session_id), start, end, false, limit)
            .await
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
        queries::list_session_telemetry_events(&self.pool, session_id).await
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

    async fn delete_link(&self, link_id: &str) -> Result<bool, StoreError> {
        links::delete(&self.pool, link_id).await
    }

    async fn list_external_mcps(&self) -> Result<Vec<ExternalMcpServer>, StoreError> {
        links::list_external_mcps(&self.pool).await
    }

    async fn save_external_mcp(&self, mcp: &ExternalMcpServer) -> Result<(), StoreError> {
        links::save_external_mcp(&self.pool, mcp).await
    }

    async fn delete_external_mcp(&self, name: &str) -> Result<bool, StoreError> {
        links::delete_external_mcp(&self.pool, name).await
    }
}

#[cfg(test)]
mod collab_tests;
#[cfg(test)]
mod schema_tests;
#[cfg(test)]
mod tests;
