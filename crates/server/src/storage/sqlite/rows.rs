//! SQLite 显式行解码（手写 `FromRow` 替代 `sqlx/macros`，避免全仓拉入过程宏编译链）。

use mesh_protocol::LinkInfo;
use sqlx::sqlite::SqliteRow;
use sqlx::{FromRow, Row};

use crate::storage::traits::StoredLink;

#[derive(Debug)]
pub(super) struct SessionRow {
    pub(super) id: String,
    pub(super) title: String,
    pub(super) provider: String,
    pub(super) model: String,
    pub(super) effort: Option<String>,
    pub(super) fast: i64,
    pub(super) thinking: i64,
    pub(super) context_tier: Option<String>,
    pub(super) agent_profiles_json: Option<String>,
    pub(super) cwd: String,
    pub(super) permission: String,
    pub(super) status: String,
    pub(super) external_id: Option<String>,
    pub(super) parent_id: Option<String>,
    pub(super) archived: i64,
    pub(super) unread: i64,
    pub(super) pinned_at: Option<i64>,
    pub(super) context_used: Option<i64>,
    pub(super) context_limit: i64,
    pub(super) created_at: i64,
    pub(super) updated_at: i64,
}

impl<'r> FromRow<'r, SqliteRow> for SessionRow {
    fn from_row(row: &'r SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            title: row.try_get("title")?,
            provider: row.try_get("provider")?,
            model: row.try_get("model")?,
            effort: row.try_get("effort")?,
            fast: row.try_get("fast")?,
            thinking: row.try_get("thinking")?,
            context_tier: row.try_get("context_tier")?,
            agent_profiles_json: row.try_get("agent_profiles_json")?,
            cwd: row.try_get("cwd")?,
            permission: row.try_get("permission")?,
            status: row.try_get("status")?,
            external_id: row.try_get("external_id")?,
            parent_id: row.try_get("parent_id")?,
            archived: row.try_get("archived")?,
            unread: row.try_get("unread")?,
            pinned_at: row.try_get("pinned_at")?,
            context_used: row.try_get("context_used")?,
            context_limit: row.try_get("context_limit")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

#[derive(Debug)]
pub(super) struct EventRow {
    pub(super) seq: i64,
    pub(super) ts: i64,
    pub(super) session_id: Option<String>,
    pub(super) payload_json: String,
}

impl<'r> FromRow<'r, SqliteRow> for EventRow {
    fn from_row(row: &'r SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            seq: row.try_get("seq")?,
            ts: row.try_get("ts")?,
            session_id: row.try_get("session_id")?,
            payload_json: row.try_get("payload_json")?,
        })
    }
}

#[derive(Debug)]
pub(super) struct LinkRow {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) token_hash: String,
    pub(super) paired_at: i64,
    pub(super) last_seen_at: i64,
}

impl<'r> FromRow<'r, SqliteRow> for LinkRow {
    fn from_row(row: &'r SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            token_hash: row.try_get("token_hash")?,
            paired_at: row.try_get("paired_at")?,
            last_seen_at: row.try_get("last_seen_at")?,
        })
    }
}

impl From<LinkRow> for StoredLink {
    fn from(row: LinkRow) -> Self {
        Self {
            info: LinkInfo {
                id: row.id,
                name: row.name,
                last_seen_at: row.last_seen_at,
            },
            token_hash: row.token_hash,
            paired_at: row.paired_at,
        }
    }
}

#[derive(Debug)]
pub(super) struct LinkInfoRow {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) last_seen_at: i64,
}

impl<'r> FromRow<'r, SqliteRow> for LinkInfoRow {
    fn from_row(row: &'r SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            last_seen_at: row.try_get("last_seen_at")?,
        })
    }
}

impl From<LinkInfoRow> for LinkInfo {
    fn from(row: LinkInfoRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            last_seen_at: row.last_seen_at,
        }
    }
}
