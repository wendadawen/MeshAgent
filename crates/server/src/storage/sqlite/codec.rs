//! SQLite 行映射、增量列迁移与枚举编解码。

use mesh_protocol::{DeviceInfo, DeviceLevel, EventEnvelope, Session};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::FromRow;

use crate::storage::traits::{StoreError, StoredDevice};

pub(super) const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS meta (\
        key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS sessions (\
        id TEXT PRIMARY KEY, title TEXT NOT NULL, provider TEXT NOT NULL, \
        model TEXT NOT NULL, cwd TEXT NOT NULL, permission TEXT NOT NULL, \
        status TEXT NOT NULL, external_id TEXT, parent_id TEXT, \
        archived INTEGER NOT NULL, context_used INTEGER, context_limit INTEGER, \
        created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, \
        effort TEXT, fast INTEGER NOT NULL DEFAULT 0, account_id TEXT, \
        worktree_branch TEXT, roster_row_id TEXT)",
    "CREATE TABLE IF NOT EXISTS events (\
        seq INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, \
        session_id TEXT, payload_json TEXT NOT NULL)",
    "CREATE INDEX IF NOT EXISTS idx_events_session_id ON events(session_id)",
    "CREATE TABLE IF NOT EXISTS devices (\
        id TEXT PRIMARY KEY, name TEXT NOT NULL, level TEXT NOT NULL, \
        token_hash TEXT NOT NULL UNIQUE, paired_at INTEGER NOT NULL, \
        last_seen_at INTEGER NOT NULL)",
    "CREATE TABLE IF NOT EXISTS accounts (\
        id TEXT PRIMARY KEY, provider TEXT NOT NULL, label TEXT NOT NULL, \
        payload_json TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS external_mcps (\
        name TEXT PRIMARY KEY, payload_json TEXT NOT NULL)",
];

/// 对既有旧库的幂等列补充（已存在该列时安全忽略）。
pub(super) const MIGRATIONS: &[&str] = &[
    "ALTER TABLE sessions ADD COLUMN effort TEXT",
    "ALTER TABLE sessions ADD COLUMN fast INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE sessions ADD COLUMN account_id TEXT",
    "ALTER TABLE sessions ADD COLUMN worktree_branch TEXT",
    "ALTER TABLE sessions ADD COLUMN roster_row_id TEXT",
];

pub(super) const SESSION_COLS: &str = "id, title, provider, model, effort, fast, cwd, permission, \
    status, account_id, external_id, parent_id, worktree_branch, roster_row_id, archived, \
    context_used, context_limit, created_at, updated_at";

pub(super) const UPSERT_SESSION_SQL: &str = "INSERT INTO sessions (id, title, provider, model, effort, fast, cwd, \
    permission, status, account_id, external_id, parent_id, worktree_branch, roster_row_id, \
    archived, context_used, context_limit, created_at, updated_at) \
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
    ON CONFLICT(id) DO UPDATE SET \
    title = excluded.title, provider = excluded.provider, model = excluded.model, \
    effort = excluded.effort, fast = excluded.fast, cwd = excluded.cwd, \
    permission = excluded.permission, status = excluded.status, \
    account_id = excluded.account_id, external_id = excluded.external_id, \
    parent_id = excluded.parent_id, worktree_branch = excluded.worktree_branch, \
    roster_row_id = excluded.roster_row_id, archived = excluded.archived, \
    context_used = excluded.context_used, context_limit = excluded.context_limit, \
    created_at = excluded.created_at, updated_at = excluded.updated_at";

#[derive(Debug, FromRow)]
pub(super) struct SessionRow {
    id: String,
    title: String,
    provider: String,
    model: String,
    effort: Option<String>,
    fast: i64,
    cwd: String,
    permission: String,
    status: String,
    account_id: Option<String>,
    external_id: Option<String>,
    parent_id: Option<String>,
    worktree_branch: Option<String>,
    roster_row_id: Option<String>,
    archived: i64,
    context_used: Option<i64>,
    context_limit: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

#[derive(Debug, FromRow)]
pub(super) struct EventRow {
    seq: i64,
    ts: i64,
    session_id: Option<String>,
    payload_json: String,
}

#[derive(Debug, FromRow)]
pub(super) struct DeviceRow {
    id: String,
    name: String,
    level: String,
    token_hash: String,
    paired_at: i64,
    last_seen_at: i64,
}

pub(super) fn query_err(err: sqlx::Error) -> StoreError {
    StoreError::Query(err.to_string())
}

pub(super) fn codec_err(err: serde_json::Error) -> StoreError {
    StoreError::Codec(err.to_string())
}

pub(super) fn enum_token<T: Serialize>(value: &T) -> Result<String, StoreError> {
    match serde_json::to_value(value).map_err(codec_err)? {
        serde_json::Value::String(text) => Ok(text),
        _ => Err(StoreError::Codec("枚举编码结果不是字符串".into())),
    }
}

pub(super) fn parse_enum<T: DeserializeOwned>(text: &str) -> Result<T, StoreError> {
    serde_json::from_value(serde_json::Value::String(text.to_owned())).map_err(codec_err)
}

pub(super) fn as_i64(value: u64, label: &str) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::Codec(format!("{label}超出存储范围")))
}

pub(super) fn as_u64(value: i64, label: &str) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| StoreError::Codec(format!("{label}数值无效")))
}

pub(super) fn opt_i64(value: Option<u64>, label: &str) -> Result<Option<i64>, StoreError> {
    value.map(|item| as_i64(item, label)).transpose()
}

pub(super) fn opt_u64(value: Option<i64>, label: &str) -> Result<Option<u64>, StoreError> {
    value.map(|item| as_u64(item, label)).transpose()
}

pub(super) fn like_pattern(query: &str) -> String {
    let mut escaped = String::new();
    for ch in query.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    format!("%{escaped}%")
}

impl SessionRow {
    pub(super) fn into_session(self) -> Result<Session, StoreError> {
        let cwd = (!self.cwd.trim().is_empty()).then_some(self.cwd);
        Ok(Session {
            id: self.id,
            title: self.title,
            provider: parse_enum(&self.provider)?,
            model: self.model,
            effort: self.effort,
            fast: self.fast != 0,
            cwd,
            permission: parse_enum(&self.permission)?,
            status: parse_enum(&self.status)?,
            account_id: self.account_id,
            external_id: self.external_id,
            parent_id: self.parent_id,
            worktree_branch: self.worktree_branch,
            roster_row_id: self.roster_row_id,
            archived: self.archived != 0,
            context_used: opt_u64(self.context_used, "context_used")?,
            context_limit: opt_u64(self.context_limit, "context_limit")?,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

impl EventRow {
    pub(super) fn into_envelope(self) -> Result<EventEnvelope, StoreError> {
        Ok(EventEnvelope {
            seq: as_u64(self.seq, "seq")?,
            ts: self.ts,
            session_id: self.session_id,
            event: serde_json::from_str(&self.payload_json).map_err(codec_err)?,
        })
    }
}

impl DeviceRow {
    pub(super) fn into_stored(self) -> Result<StoredDevice, StoreError> {
        // 兼容历史库中旧 `read` 记录，平滑映射为 `Write`。
        let level = if self.level == "read" {
            DeviceLevel::Write
        } else {
            parse_enum(&self.level)?
        };
        Ok(StoredDevice {
            info: DeviceInfo {
                id: self.id,
                name: self.name,
                level,
                paired_at: self.paired_at,
                last_seen_at: self.last_seen_at,
            },
            token_hash: self.token_hash,
        })
    }
}
