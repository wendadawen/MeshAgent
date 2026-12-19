//! SQLite 显式行解码（声明式 `sqlite_row!` 宏统一生成结构体、`FromRow` 与 `*_COLS`，零过程宏依赖）。

use mesh_protocol::LinkInfo;
use sqlx::sqlite::SqliteRow;
use sqlx::{FromRow, Row};

use crate::storage::StoredLink;

macro_rules! sqlite_row {
    ($cols_const:ident, $name:ident { $first:ident : $first_ty:ty $(, $field:ident : $ty:ty)* $(,)? }) => {
        pub(super) const $cols_const: &str =
            concat!(stringify!($first) $(, ", ", stringify!($field))*);

        #[derive(Debug)]
        pub(super) struct $name {
            pub(super) $first: $first_ty,
            $(pub(super) $field: $ty,)*
        }

        impl<'r> FromRow<'r, SqliteRow> for $name {
            fn from_row(row: &'r SqliteRow) -> Result<Self, sqlx::Error> {
                Ok(Self {
                    $first: row.try_get(stringify!($first))?,
                    $($field: row.try_get(stringify!($field))?,)*
                })
            }
        }
    };
}

sqlite_row!(SESSION_COLS, SessionRow {
    id: String,
    title: String,
    provider: String,
    model: String,
    effort: Option<String>,
    fast: i64,
    thinking: i64,
    context_tier: Option<String>,
    agent_profiles_json: Option<String>,
    cwd: String,
    permission: String,
    status: String,
    external_id: Option<String>,
    parent_id: Option<String>,
    archived: i64,
    unread: i64,
    pinned_at: Option<i64>,
    context_used: Option<i64>,
    context_limit: i64,
    created_at: i64,
    updated_at: i64,
});

sqlite_row!(EVENT_COLS, EventRow {
    seq: i64,
    ts: i64,
    session_id: Option<String>,
    payload_json: String,
});

sqlite_row!(COLLAB_TURN_COLS, CollabTurnRow {
    turn_id: String,
    parent_id: String,
    child_id: String,
    round: i64,
    status: String,
    start_seq: Option<i64>,
    end_seq: Option<i64>,
    error: Option<String>,
    handled_at: Option<i64>,
    created_at: i64,
    finished_at: Option<i64>,
});

// 含凭证哈希的完整 Link 列（仅鉴权查询使用）。
sqlite_row!(
    LINK_COLS,
    LinkRow {
        id: String,
        name: String,
        token_hash: String,
        paired_at: i64,
        last_seen_at: i64,
    }
);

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

// 对外展示用的 Link 列，不投影 `token_hash`。
sqlite_row!(
    LINK_INFO_COLS,
    LinkInfoRow {
        id: String,
        name: String,
        last_seen_at: i64,
    }
);

impl From<LinkInfoRow> for LinkInfo {
    fn from(row: LinkInfoRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            last_seen_at: row.last_seen_at,
        }
    }
}
