//! Link 凭证只存哈希。开发期 v4 库可能含旧等级，仅承认已明确配对为 admin 的行。

use mesh_protocol::{ExternalMcpServer, LinkInfo};
use sqlx::SqlitePool;

use super::codec::{LinkRow, codec_err, query_err};
use crate::storage::traits::{StoreError, StoredLink};

pub(super) async fn save(pool: &SqlitePool, link: &StoredLink) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO links (id, name, level, token_hash, paired_at, last_seen_at) \
         VALUES (?, ?, 'admin', ?, ?, ?)",
    )
    .bind(&link.info.id)
    .bind(&link.info.name)
    .bind(&link.token_hash)
    .bind(link.paired_at)
    .bind(link.info.last_seen_at)
    .execute(pool)
    .await
    .map_err(query_err)?;
    Ok(())
}

pub(super) async fn get(pool: &SqlitePool, link_id: &str) -> Result<Option<LinkInfo>, StoreError> {
    let row: Option<LinkRow> = sqlx::query_as(
        "SELECT id, name, token_hash, paired_at, last_seen_at \
         FROM links WHERE level = 'admin' AND id = ?",
    )
    .bind(link_id)
    .fetch_optional(pool)
    .await
    .map_err(query_err)?;
    Ok(row.map(|r| StoredLink::from(r).info))
}

pub(super) async fn find_by_token_hash(
    pool: &SqlitePool,
    token_hash: &str,
) -> Result<Option<StoredLink>, StoreError> {
    let row: Option<LinkRow> = sqlx::query_as(
        "SELECT id, name, token_hash, paired_at, last_seen_at \
         FROM links WHERE level = 'admin' AND token_hash = ?",
    )
    .bind(token_hash)
    .fetch_optional(pool)
    .await
    .map_err(query_err)?;
    Ok(row.map(StoredLink::from))
}

pub(super) async fn list(pool: &SqlitePool) -> Result<Vec<LinkInfo>, StoreError> {
    let rows: Vec<LinkRow> = sqlx::query_as(
        "SELECT id, name, token_hash, paired_at, last_seen_at \
         FROM links WHERE level = 'admin' ORDER BY paired_at ASC",
    )
    .fetch_all(pool)
    .await
    .map_err(query_err)?;
    Ok(rows.into_iter().map(|r| StoredLink::from(r).info).collect())
}

pub(super) async fn touch(
    pool: &SqlitePool,
    link_id: &str,
    seen_at: i64,
) -> Result<(), StoreError> {
    sqlx::query("UPDATE links SET last_seen_at = ? WHERE level = 'admin' AND id = ?")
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
    let result = sqlx::query("UPDATE links SET name = ? WHERE level = 'admin' AND id = ?")
        .bind(name)
        .bind(link_id)
        .execute(pool)
        .await
        .map_err(query_err)?;
    Ok(result.rows_affected() > 0)
}

pub(super) async fn delete(pool: &SqlitePool, link_id: &str) -> Result<bool, StoreError> {
    let result = sqlx::query("DELETE FROM links WHERE level = 'admin' AND id = ?")
        .bind(link_id)
        .execute(pool)
        .await
        .map_err(query_err)?;
    Ok(result.rows_affected() > 0)
}

pub(super) async fn list_external_mcps(
    pool: &SqlitePool,
) -> Result<Vec<ExternalMcpServer>, StoreError> {
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT payload_json FROM external_mcps ORDER BY name ASC")
            .fetch_all(pool)
            .await
            .map_err(query_err)?;
    rows.into_iter()
        .map(|row| serde_json::from_str(&row.0).map_err(codec_err))
        .collect()
}

pub(super) async fn save_external_mcp(
    pool: &SqlitePool,
    mcp: &ExternalMcpServer,
) -> Result<(), StoreError> {
    let payload = serde_json::to_string(mcp).map_err(codec_err)?;
    sqlx::query(
        "INSERT INTO external_mcps (name, payload_json) VALUES (?, ?) \
         ON CONFLICT(name) DO UPDATE SET payload_json = excluded.payload_json",
    )
    .bind(&mcp.name)
    .bind(payload)
    .execute(pool)
    .await
    .map_err(query_err)?;
    Ok(())
}

pub(super) async fn delete_external_mcp(pool: &SqlitePool, name: &str) -> Result<bool, StoreError> {
    let res = sqlx::query("DELETE FROM external_mcps WHERE name = ?")
        .bind(name)
        .execute(pool)
        .await
        .map_err(query_err)?;
    Ok(res.rows_affected() > 0)
}
