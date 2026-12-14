//! Link 凭证哈希与外部 MCP 持久化（已配对 Link 一律平等，不区分旧等级列）。

use mesh_protocol::{ExternalMcpServer, LinkInfo};
use sqlx::SqlitePool;

use super::codec::{LINK_COLS, LINK_INFO_COLS, LinkInfoRow, LinkRow, codec_err, query_err};
use crate::storage::traits::{StoreError, StoredLink};

pub(super) async fn save(pool: &SqlitePool, link: &StoredLink) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO links (id, name, token_hash, paired_at, last_seen_at) \
         VALUES (?, ?, ?, ?, ?)",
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
    let sql = format!("SELECT {LINK_INFO_COLS} FROM links WHERE id = ?");
    let row: Option<LinkInfoRow> = sqlx::query_as(&sql)
        .bind(link_id)
        .fetch_optional(pool)
        .await
        .map_err(query_err)?;
    Ok(row.map(LinkInfo::from))
}

pub(super) async fn find_by_token_hash(
    pool: &SqlitePool,
    token_hash: &str,
) -> Result<Option<StoredLink>, StoreError> {
    let sql = format!("SELECT {LINK_COLS} FROM links WHERE token_hash = ?");
    let row: Option<LinkRow> = sqlx::query_as(&sql)
        .bind(token_hash)
        .fetch_optional(pool)
        .await
        .map_err(query_err)?;
    Ok(row.map(StoredLink::from))
}

pub(super) async fn list(pool: &SqlitePool) -> Result<Vec<LinkInfo>, StoreError> {
    let sql = format!("SELECT {LINK_INFO_COLS} FROM links ORDER BY paired_at ASC");
    let rows: Vec<LinkInfoRow> = sqlx::query_as(&sql)
        .fetch_all(pool)
        .await
        .map_err(query_err)?;
    Ok(rows.into_iter().map(LinkInfo::from).collect())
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

pub(super) async fn delete(pool: &SqlitePool, link_id: &str) -> Result<bool, StoreError> {
    let result = sqlx::query("DELETE FROM links WHERE id = ?")
        .bind(link_id)
        .execute(pool)
        .await
        .map_err(query_err)?;
    Ok(result.rows_affected() > 0)
}

/// 逐行容错反序列化外部 MCP 配置：单行损坏仅记录告警并跳过，不阻断全会话启动。
pub(super) async fn list_external_mcps(
    pool: &SqlitePool,
) -> Result<Vec<ExternalMcpServer>, StoreError> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT name, payload_json FROM external_mcps ORDER BY name ASC")
            .fetch_all(pool)
            .await
            .map_err(query_err)?;
    Ok(rows
        .into_iter()
        .filter_map(|(name, payload)| match serde_json::from_str(&payload) {
            Ok(server) => Some(server),
            Err(err) => {
                tracing::warn!(mcp_name = %name, "跳过无法解码的外部 MCP 配置：{err}");
                None
            }
        })
        .collect())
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
