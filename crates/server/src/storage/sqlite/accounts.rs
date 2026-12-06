//! 账号配置表与外部 MCP 配置表的 SQL。

use mesh_protocol::{AccountProfile, ExternalMcpServer};
use sqlx::SqlitePool;

use super::codec::{codec_err, query_err};
use crate::storage::traits::StoreError;

pub(super) async fn list_accounts(pool: &SqlitePool) -> Result<Vec<AccountProfile>, StoreError> {
    let rows: Vec<(String,)> = sqlx::query_as("SELECT payload_json FROM accounts ORDER BY id ASC")
        .fetch_all(pool)
        .await
        .map_err(query_err)?;
    rows.into_iter()
        .map(|row| serde_json::from_str(&row.0).map_err(codec_err))
        .collect()
}

pub(super) async fn save_account(
    pool: &SqlitePool,
    account: &AccountProfile,
) -> Result<(), StoreError> {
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
    .execute(pool)
    .await
    .map_err(query_err)?;
    Ok(())
}

pub(super) async fn delete_account(
    pool: &SqlitePool,
    account_id: &str,
) -> Result<bool, StoreError> {
    let res = sqlx::query("DELETE FROM accounts WHERE id = ?")
        .bind(account_id)
        .execute(pool)
        .await
        .map_err(query_err)?;
    Ok(res.rows_affected() > 0)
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
