//! Link 凭证哈希与外部 MCP 持久化（已配对 Link 一律平等，不区分旧等级列）。

use mesh_protocol::{ExternalMcpServer, LinkInfo};
use sqlx::Row;

use super::SqliteStore;
use super::codec::{LINK_COLS, LINK_INFO_COLS, codec_err, is_unique_violation, query_err};
use crate::storage::{StoreError, StoredLink};

fn link_info(row: &sqlx::sqlite::SqliteRow) -> Result<LinkInfo, StoreError> {
    Ok(LinkInfo {
        id: row.try_get("id").map_err(query_err)?,
        name: row.try_get("name").map_err(query_err)?,
        last_seen_at: row.try_get("last_seen_at").map_err(query_err)?,
    })
}

impl SqliteStore {
    pub async fn save_link(&self, link: &StoredLink) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO links (id, name, token_hash, paired_at, last_seen_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&link.info.id)
        .bind(&link.info.name)
        .bind(&link.token_hash)
        .bind(link.paired_at)
        .bind(link.info.last_seen_at)
        .execute(&self.pool)
        .await
        .map_err(|err| {
            if is_unique_violation(&err) {
                StoreError::Conflict(format!("Link ID 或凭证哈希已存在: {err}"))
            } else {
                query_err(err)
            }
        })?;
        Ok(())
    }

    pub async fn get_link(&self, link_id: &str) -> Result<Option<LinkInfo>, StoreError> {
        let sql = format!("SELECT {LINK_INFO_COLS} FROM links WHERE id = ?");
        let Some(row) = sqlx::query(&sql)
            .bind(link_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(query_err)?
        else {
            return Ok(None);
        };
        link_info(&row).map(Some)
    }

    pub async fn find_link_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<StoredLink>, StoreError> {
        let sql = format!("SELECT {LINK_COLS} FROM links WHERE token_hash = ?");
        let Some(row) = sqlx::query(&sql)
            .bind(token_hash)
            .fetch_optional(&self.pool)
            .await
            .map_err(query_err)?
        else {
            return Ok(None);
        };
        Ok(Some(StoredLink {
            info: link_info(&row)?,
            token_hash: row.try_get("token_hash").map_err(query_err)?,
            paired_at: row.try_get("paired_at").map_err(query_err)?,
        }))
    }

    pub async fn list_links(&self) -> Result<Vec<LinkInfo>, StoreError> {
        let sql = format!("SELECT {LINK_INFO_COLS} FROM links ORDER BY paired_at ASC");
        let rows = sqlx::query(&sql)
            .fetch_all(&self.pool)
            .await
            .map_err(query_err)?;
        rows.iter().map(link_info).collect()
    }

    pub async fn list_link_token_hashes(&self) -> Result<Vec<(String, String)>, StoreError> {
        sqlx::query_as("SELECT id,token_hash FROM links ORDER BY paired_at ASC")
            .fetch_all(&self.pool)
            .await
            .map_err(query_err)
    }

    pub async fn touch_link(&self, link_id: &str, seen_at: i64) -> Result<(), StoreError> {
        #[cfg(test)]
        if self
            .fail_touch_link
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(StoreError::Query("模拟磁盘短暂写锁失败".into()));
        }
        sqlx::query("UPDATE links SET last_seen_at = ? WHERE id = ?")
            .bind(seen_at)
            .bind(link_id)
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(())
    }

    pub async fn rename_link(&self, link_id: &str, name: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("UPDATE links SET name = ? WHERE id = ?")
            .bind(name)
            .bind(link_id)
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(result.rows_affected() > 0)
    }

    /// 首次确认与过期删除互斥，已撤销的设备不能重新生效。
    pub async fn confirm_link(&self, id: &str, now: i64, cutoff: i64) -> Result<bool, StoreError> {
        let result=sqlx::query("UPDATE links SET last_seen_at = ? WHERE id = ? AND (last_seen_at > 0 OR paired_at > ?)")
            .bind(now).bind(id).bind(cutoff).execute(&self.pool).await.map_err(query_err)?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn delete_unconfirmed_links(&self, cutoff: i64) -> Result<Vec<String>, StoreError> {
        sqlx::query_scalar(
            "DELETE FROM links WHERE last_seen_at = 0 AND paired_at <= ? RETURNING id",
        )
        .bind(cutoff)
        .fetch_all(&self.pool)
        .await
        .map_err(query_err)
    }

    pub async fn delete_link(&self, link_id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM links WHERE id = ?")
            .bind(link_id)
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn list_external_mcps(&self) -> Result<Vec<ExternalMcpServer>, StoreError> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT name,payload_json FROM external_mcps ORDER BY name")
                .fetch_all(&self.pool)
                .await
                .map_err(query_err)?;
        rows.into_iter()
            .map(|(_, payload)| serde_json::from_str(&payload).map_err(codec_err))
            .collect()
    }

    /// 写入一项外部 MCP；`replacing` 为改名前的名称，和新项在同一事务里删除。
    pub async fn save_external_mcp(
        &self,
        mcp: &ExternalMcpServer,
        replacing: Option<&str>,
    ) -> Result<(), StoreError> {
        let payload = serde_json::to_string(mcp).map_err(codec_err)?;
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        if let Some(old) = replacing {
            sqlx::query("DELETE FROM external_mcps WHERE name = ?")
                .bind(old)
                .execute(&mut *tx)
                .await
                .map_err(query_err)?;
        }
        // 驱动与提示词匹配均大小写不敏感，使用 Rust Unicode 小写折叠禁止仅大小写不同的非 ASCII 重名 MCP（V50-060）。
        let target_lower = mcp.name.to_lowercase();
        let existing_names: Vec<String> =
            sqlx::query_scalar("SELECT name FROM external_mcps WHERE name != ?")
                .bind(&mcp.name)
                .fetch_all(&mut *tx)
                .await
                .map_err(query_err)?;
        if let Some(existing) = existing_names
            .into_iter()
            .find(|name| name.to_lowercase() == target_lower)
        {
            return Err(StoreError::Conflict(format!(
                "外部 MCP 名称 {} 与已有项 {} 仅大小写不同，存在冲突",
                mcp.name, existing
            )));
        }
        sqlx::query(
            "INSERT INTO external_mcps (name, payload_json) VALUES (?, ?) \
             ON CONFLICT(name) DO UPDATE SET payload_json = excluded.payload_json",
        )
        .bind(&mcp.name)
        .bind(payload)
        .execute(&mut *tx)
        .await
        .map_err(query_err)?;
        tx.commit().await.map_err(query_err)?;
        Ok(())
    }

    pub async fn delete_external_mcp(&self, name: &str) -> Result<bool, StoreError> {
        let res = sqlx::query("DELETE FROM external_mcps WHERE name = ?")
            .bind(name)
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(res.rows_affected() > 0)
    }
}
