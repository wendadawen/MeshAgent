//! SQLite 持久化：会话、事件序号、设备令牌哈希与节点元数据。

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{AccountProfile, DeviceInfo, Event, EventEnvelope, ExternalMcpServer, Session};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

use crate::storage::traits::{Store, StoreError, StoredDevice};

mod codec;

use codec::{
    DeviceRow, EventRow, MIGRATIONS, SCHEMA, SESSION_COLS, SessionRow, UPSERT_SESSION_SQL, as_i64,
    as_u64, codec_err, enum_token, like_pattern, opt_i64, query_err,
};

/// 基于 SQLite 的存储实现。
pub struct SqliteStore {
    pool: SqlitePool,
}

impl SqliteStore {
    /// 打开数据目录下的 `mesh.db`，开启 WAL 与 5 秒忙等等待，并幂等建表。
    pub async fn open(data_dir: &Path) -> Result<Self, StoreError> {
        tokio::fs::create_dir_all(data_dir)
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
        let options = SqliteConnectOptions::new()
            .filename(data_dir.join("mesh.db"))
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_millis(5000));
        Self::connect(options, false).await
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
        for stmt in MIGRATIONS {
            if let Err(err) = sqlx::query(stmt).execute(&pool).await
                && !err.to_string().contains("duplicate column")
            {
                return Err(StoreError::Init(err.to_string()));
            }
        }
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

    async fn save_session(&self, session: &Session) -> Result<(), StoreError> {
        let provider = enum_token(&session.provider)?;
        let permission = enum_token(&session.permission)?;
        let status = enum_token(&session.status)?;
        let archived: i64 = if session.archived { 1 } else { 0 };
        let fast: i64 = if session.fast { 1 } else { 0 };
        let cwd = session.cwd.as_deref().unwrap_or("");
        sqlx::query(UPSERT_SESSION_SQL)
            .bind(&session.id)
        .bind(&session.title)
        .bind(provider)
        .bind(&session.model)
        .bind(&session.effort)
        .bind(fast)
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
        .bind(opt_i64(session.context_limit, "context_limit")?)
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
        let rows: Vec<EventRow> = sqlx::query_as(
            "SELECT seq, ts, session_id, payload_json FROM ( \
                SELECT seq, ts, session_id, payload_json FROM events \
                WHERE session_id = ? ORDER BY seq DESC LIMIT ? \
             ) ORDER BY seq ASC",
        )
        .bind(session_id)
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

    async fn save_device(&self, device: &StoredDevice) -> Result<(), StoreError> {
        let level = enum_token(&device.info.level)?;
        sqlx::query(
            "INSERT INTO devices (id, name, level, token_hash, paired_at, last_seen_at) \
             VALUES (?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET \
             name = excluded.name, level = excluded.level, token_hash = excluded.token_hash, \
             paired_at = excluded.paired_at, last_seen_at = excluded.last_seen_at",
        )
        .bind(&device.info.id)
        .bind(&device.info.name)
        .bind(level)
        .bind(&device.token_hash)
        .bind(device.info.paired_at)
        .bind(device.info.last_seen_at)
        .execute(&self.pool)
        .await
        .map_err(query_err)?;
        Ok(())
    }

    async fn find_device_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<StoredDevice>, StoreError> {
        let row: Option<DeviceRow> = sqlx::query_as(
            "SELECT id, name, level, token_hash, paired_at, last_seen_at \
             FROM devices WHERE token_hash = ?",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await
        .map_err(query_err)?;
        row.map(DeviceRow::into_stored).transpose()
    }

    async fn list_devices(&self) -> Result<Vec<DeviceInfo>, StoreError> {
        let rows: Vec<DeviceRow> = sqlx::query_as(
            "SELECT id, name, level, token_hash, paired_at, last_seen_at \
             FROM devices ORDER BY paired_at ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(query_err)?;
        rows.into_iter()
            .map(|row| row.into_stored().map(|device| device.info))
            .collect()
    }

    async fn touch_device(&self, device_id: &str, seen_at: i64) -> Result<(), StoreError> {
        sqlx::query("UPDATE devices SET last_seen_at = ? WHERE id = ?")
            .bind(seen_at)
            .bind(device_id)
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(())
    }

    async fn delete_device(&self, device_id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM devices WHERE id = ?")
            .bind(device_id)
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(result.rows_affected() > 0)
    }

    async fn list_accounts(&self) -> Result<Vec<AccountProfile>, StoreError> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT payload_json FROM accounts ORDER BY id ASC")
                .fetch_all(&self.pool)
                .await
                .map_err(query_err)?;
        rows.into_iter()
            .map(|row| serde_json::from_str(&row.0).map_err(codec_err))
            .collect()
    }

    async fn save_account(&self, account: &AccountProfile) -> Result<(), StoreError> {
        let payload = serde_json::to_string(account).map_err(codec_err)?;
        sqlx::query(
            "INSERT INTO accounts (id, provider, label, payload_json) VALUES (?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET \
             provider = excluded.provider, label = excluded.label, payload_json = excluded.payload_json",
        )
        .bind(&account.id)
        .bind(account.provider.as_str())
        .bind(&account.label)
        .bind(payload)
        .execute(&self.pool)
        .await
        .map_err(query_err)?;
        Ok(())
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_protocol::{DeviceLevel, PermissionMode, ProviderKind, SessionStatus};

    fn sample_session(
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
            cwd: Some(cwd.to_owned()),
            permission: PermissionMode::Ask,
            status: if archived {
                SessionStatus::Archived
            } else {
                SessionStatus::Idle
            },
            account_id: None,
            external_id: None,
            parent_id: None,
            worktree_branch: None,
            roster_row_id: None,
            archived,
            context_used: Some(12),
            context_limit: Some(128),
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
                Event::Notice {
                    title: "t".into(),
                    body: "b".into(),
                    level: mesh_protocol::NoticeLevel::Info,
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

        let session_events = store.list_session_events("s1", 10).await?;
        assert_eq!(session_events.len(), 2);
        assert_eq!(session_events[0].seq, first.seq);
        assert_eq!(session_events[1].seq, third.seq);
        Ok(())
    }

    #[tokio::test]
    async fn devices_accounts_and_file_roundtrip() -> Result<(), StoreError> {
        let store = SqliteStore::open_in_memory().await?;
        let device = StoredDevice {
            info: DeviceInfo {
                id: "dev-1".into(),
                name: "Pixel".into(),
                level: DeviceLevel::Write,
                paired_at: 10,
                last_seen_at: 10,
            },
            token_hash: "hash-1".into(),
        };
        store.save_device(&device).await?;
        store.touch_device("dev-1", 99).await?;
        let found = store.find_device_by_token_hash("hash-1").await?;
        let Some(found) = found else {
            return Err(StoreError::NotFound("hash-1".into()));
        };
        assert_eq!(found.info.last_seen_at, 99);
        assert_eq!(store.list_devices().await?.len(), 1);
        assert!(store.delete_device("dev-1").await?);
        assert!(!store.delete_device("dev-1").await?);
        assert!(store.find_device_by_token_hash("hash-1").await?.is_none());

        store.set_meta("node_id", "node-1").await?;
        assert_eq!(store.get_meta("node_id").await?.as_deref(), Some("node-1"));

        let account = AccountProfile {
            id: "acc-1".into(),
            provider: ProviderKind::Mock,
            label: "测试账号".into(),
            home_dir: None,
            api_base_url: None,
            proxy_url: None,
            block_cn_direct: true,
        };
        store.save_account(&account).await?;
        assert_eq!(store.list_accounts().await?, vec![account]);

        let mcp = ExternalMcpServer {
            name: "browser".into(),
            command: "npx".into(),
            args: vec!["mcp".into()],
            env: vec![("K".into(), "V".into())],
        };
        store.save_external_mcp(&mcp).await?;
        assert_eq!(store.list_external_mcps().await?, vec![mcp]);

        let dir = std::env::temp_dir().join(format!("mesh-sqlite-{}", uuid::Uuid::new_v4()));
        let opened = SqliteStore::open(&dir).await?;
        opened.set_meta("k", "v").await?;
        drop(opened);
        let reopened = SqliteStore::open(&dir).await?;
        assert_eq!(reopened.get_meta("k").await?.as_deref(), Some("v"));
        drop(reopened);
        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(())
    }
}
