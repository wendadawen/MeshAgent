//! SQLite 持久化：会话、事件序号、Link 凭证哈希与节点元数据。

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{
    AccountProfile, Event, EventEnvelope, ExternalMcpServer, LinkInfo, LinkLevel, Session,
};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

use crate::storage::secrets::{
    AccountSecrets, ensure_private_dir, precreate_private_file, tighten_private_file,
};
use crate::storage::traits::{Store, StoreError, StoredLink};

mod accounts;
mod codec;
mod links;

use codec::{
    EventRow, SCHEMA, SESSION_COLS, SessionRow, UPSERT_SESSION_SQL, as_i64, as_u64, codec_err,
    enum_token, like_pattern, opt_i64, query_err,
};

/// 基于 SQLite 的存储实现。
pub struct SqliteStore {
    pool: SqlitePool,
    secrets: AccountSecrets,
}

impl SqliteStore {
    /// 打开数据目录下的 `mesh.db`，强制收紧目录与数据库文件权限（`0o700`/`0o600`），开启 WAL 并幂等建表。
    pub async fn open(data_dir: &Path) -> Result<Self, StoreError> {
        ensure_private_dir(data_dir)?;
        let db_path = data_dir.join("mesh.db");
        precreate_private_file(&db_path)?;
        let secrets = AccountSecrets::open(data_dir)?;
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_millis(5000));
        let store = Self::connect(options, false, secrets).await?;
        tighten_private_file(&db_path)?;
        tighten_private_file(&data_dir.join("mesh.db-wal"))?;
        tighten_private_file(&data_dir.join("mesh.db-shm"))?;
        Ok(store)
    }

    /// 单连接内存库，供单元测试快速往返。
    pub async fn open_in_memory() -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")
            .map_err(|err| StoreError::Init(err.to_string()))?;
        Self::connect(options, true, AccountSecrets::in_memory()).await
    }

    async fn connect(
        options: SqliteConnectOptions,
        memory: bool,
        secrets: AccountSecrets,
    ) -> Result<Self, StoreError> {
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
        Ok(Self { pool, secrets })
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
        let mut tx = self.pool.begin().await.map_err(query_err)?;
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
        let fast: i64 = if session.fast { 1 } else { 0 };
        let thinking: i64 = if session.thinking { 1 } else { 0 };
        let cwd = session.cwd.as_deref().unwrap_or("");
        sqlx::query(UPSERT_SESSION_SQL)
            .bind(&session.id)
            .bind(&session.title)
            .bind(provider)
            .bind(&session.model)
            .bind(&session.effort)
            .bind(fast)
            .bind(thinking)
            .bind(cwd)
            .bind(permission)
            .bind(status)
            .bind(&session.account_id)
            .bind(&session.external_id)
            .bind(&session.parent_id)
            .bind(&session.worktree_branch)
            .bind(&session.roster_row_id)
            .bind(archived)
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

    async fn append_event(
        &self,
        session_id: Option<&str>,
        event: Event,
    ) -> Result<EventEnvelope, StoreError> {
        let ts = chrono::Utc::now().timestamp_millis();
        let payload = serde_json::to_string(&event).map_err(codec_err)?;
        let result =
            sqlx::query("INSERT INTO events (ts, session_id, payload_json) VALUES (?, ?, ?)")
                .bind(ts)
                .bind(session_id)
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

    async fn list_session_events(
        &self,
        session_id: &str,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        self.list_session_events_before(session_id, None, limit)
            .await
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
               AND (payload_json LIKE '%\"turn_finished\"%' \
                 OR payload_json LIKE '%\"context_updated\"%' \
                 OR payload_json LIKE '%\"session_cleared\"%' \
                 OR payload_json LIKE '%\"agent_switched\"%') \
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
             WHERE ts >= ? AND payload_json LIKE '%\"turn_finished\"%' ORDER BY seq ASC",
        )
        .bind(since_ts)
        .fetch_all(&self.pool)
        .await
        .map_err(query_err)?;
        rows.into_iter().map(EventRow::into_envelope).collect()
    }

    async fn save_link(&self, link: &StoredLink) -> Result<(), StoreError> {
        links::save(&self.pool, link).await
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

    async fn list_accounts(&self) -> Result<Vec<AccountProfile>, StoreError> {
        accounts::list_accounts(&self.pool).await
    }

    async fn save_account(&self, account: &AccountProfile) -> Result<(), StoreError> {
        accounts::save_account(&self.pool, account).await
    }

    async fn delete_account(&self, account_id: &str) -> Result<bool, StoreError> {
        let removed = accounts::delete_account(&self.pool, account_id).await?;
        self.secrets.set(account_id, None)?;
        Ok(removed)
    }

    async fn get_account_secret(&self, account_id: &str) -> Result<Option<String>, StoreError> {
        self.secrets.get(account_id)
    }

    async fn set_account_secret(
        &self,
        account_id: &str,
        secret: Option<&str>,
    ) -> Result<(), StoreError> {
        self.secrets.set(account_id, secret)
    }

    async fn list_external_mcps(&self) -> Result<Vec<ExternalMcpServer>, StoreError> {
        accounts::list_external_mcps(&self.pool).await
    }

    async fn save_external_mcp(&self, mcp: &ExternalMcpServer) -> Result<(), StoreError> {
        accounts::save_external_mcp(&self.pool, mcp).await
    }
}

#[cfg(test)]
mod tests;
