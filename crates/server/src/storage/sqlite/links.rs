//! Link 凭证表的 SQL（库中只存凭证哈希，不存明文）。

use mesh_protocol::{LinkInfo, LinkLevel};
use sqlx::SqlitePool;

use super::codec::{LinkRow, enum_token, query_err};
use crate::storage::traits::{StoreError, StoredLink};

pub(super) async fn save(pool: &SqlitePool, link: &StoredLink) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO links (id, name, level, token_hash, paired_at, last_seen_at) \
         VALUES (?, ?, ?, ?, ?, ?) \
         ON CONFLICT(id) DO UPDATE SET \
         name = excluded.name, level = excluded.level, token_hash = excluded.token_hash, \
         paired_at = excluded.paired_at, last_seen_at = excluded.last_seen_at",
    )
    .bind(&link.info.id)
    .bind(&link.info.name)
    .bind(enum_token(&link.info.level)?)
    .bind(&link.token_hash)
    .bind(link.info.paired_at)
    .bind(link.info.last_seen_at)
    .execute(pool)
    .await
    .map_err(query_err)?;
    Ok(())
}

pub(super) async fn get(pool: &SqlitePool, link_id: &str) -> Result<Option<LinkInfo>, StoreError> {
    let row: Option<LinkRow> = sqlx::query_as(
        "SELECT id, name, level, token_hash, paired_at, last_seen_at \
         FROM links WHERE id = ?",
    )
    .bind(link_id)
    .fetch_optional(pool)
    .await
    .map_err(query_err)?;
    row.map(|r| r.into_stored().map(|s| s.info)).transpose()
}

pub(super) async fn find_by_token_hash(
    pool: &SqlitePool,
    token_hash: &str,
) -> Result<Option<StoredLink>, StoreError> {
    let row: Option<LinkRow> = sqlx::query_as(
        "SELECT id, name, level, token_hash, paired_at, last_seen_at \
         FROM links WHERE token_hash = ?",
    )
    .bind(token_hash)
    .fetch_optional(pool)
    .await
    .map_err(query_err)?;
    row.map(LinkRow::into_stored).transpose()
}

pub(super) async fn list(pool: &SqlitePool) -> Result<Vec<LinkInfo>, StoreError> {
    let rows: Vec<LinkRow> = sqlx::query_as(
        "SELECT id, name, level, token_hash, paired_at, last_seen_at \
         FROM links ORDER BY paired_at ASC",
    )
    .fetch_all(pool)
    .await
    .map_err(query_err)?;
    rows.into_iter()
        .map(|row| row.into_stored().map(|link| link.info))
        .collect()
}

pub(super) async fn touch(
    pool: &SqlitePool,
    link_id: &str,
    seen_at: i64,
) -> Result<(), StoreError> {
    sqlx::query("UPDATE links SET last_seen_at = ? WHERE id = ?")
        .bind(seen_at)
        .bind(link_id)
        .execute(pool)
        .await
        .map_err(query_err)?;
    Ok(())
}

pub(super) async fn rename(
    pool: &SqlitePool,
    link_id: &str,
    name: &str,
) -> Result<bool, StoreError> {
    let result = sqlx::query("UPDATE links SET name = ? WHERE id = ?")
        .bind(name)
        .bind(link_id)
        .execute(pool)
        .await
        .map_err(query_err)?;
    Ok(result.rows_affected() > 0)
}

pub(super) async fn update_level(
    pool: &SqlitePool,
    link_id: &str,
    level: LinkLevel,
) -> Result<bool, StoreError> {
    let result = sqlx::query("UPDATE links SET level = ? WHERE id = ?")
        .bind(enum_token(&level)?)
        .bind(link_id)
        .execute(pool)
        .await
        .map_err(query_err)?;
    Ok(result.rows_affected() > 0)
}

pub(super) async fn delete(pool: &SqlitePool, link_id: &str) -> Result<bool, StoreError> {
    let result = sqlx::query("DELETE FROM links WHERE id = ?")
        .bind(link_id)
        .execute(pool)
        .await
        .map_err(query_err)?;
    Ok(result.rows_affected() > 0)
}
