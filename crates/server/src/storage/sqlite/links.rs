//! Link 凭证哈希与外部 MCP 持久化（已配对 Link 一律平等，不区分旧等级列）。

use mesh_protocol::{ExternalMcpServer, LinkInfo};

use super::SqliteStore;
use super::codec::{LINK_COLS, LINK_INFO_COLS, LinkInfoRow, LinkRow, codec_err, query_err};
use crate::storage::{StoreError, StoredLink};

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
        .map_err(query_err)?;
        Ok(())
    }

    pub async fn get_link(&self, link_id: &str) -> Result<Option<LinkInfo>, StoreError> {
        let sql = format!("SELECT {LINK_INFO_COLS} FROM links WHERE id = ?");
        let row: Option<LinkInfoRow> = sqlx::query_as(&sql)
            .bind(link_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(row.map(LinkInfo::from))
    }

    pub async fn find_link_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<StoredLink>, StoreError> {
        let sql = format!("SELECT {LINK_COLS} FROM links WHERE token_hash = ?");
        let row: Option<LinkRow> = sqlx::query_as(&sql)
            .bind(token_hash)
            .fetch_optional(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(row.map(StoredLink::from))
    }

    pub async fn list_links(&self) -> Result<Vec<LinkInfo>, StoreError> {
        let sql = format!("SELECT {LINK_INFO_COLS} FROM links ORDER BY paired_at ASC");
        let rows: Vec<LinkInfoRow> = sqlx::query_as(&sql)
            .fetch_all(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(rows.into_iter().map(LinkInfo::from).collect())
    }

    /// 返回全部未撤销 Link 的 `(link_id, token_hash)` 列表，供鉴权层构建常驻哈希索引。
    pub async fn list_link_token_hashes(&self) -> Result<Vec<(String, String)>, StoreError> {
        sqlx::query_as("SELECT id, token_hash FROM links ORDER BY paired_at ASC")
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

    pub async fn delete_link(&self, link_id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM links WHERE id = ?")
            .bind(link_id)
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(result.rows_affected() > 0)
    }

    /// 逐行容错反序列化外部 MCP 配置：单行损坏仅记录告警并跳过，不阻断全会话启动。
    pub async fn list_external_mcps(&self) -> Result<Vec<ExternalMcpServer>, StoreError> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT name, payload_json FROM external_mcps ORDER BY name ASC")
                .fetch_all(&self.pool)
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

    pub async fn save_external_mcp(&self, mcp: &ExternalMcpServer) -> Result<(), StoreError> {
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

    pub async fn delete_external_mcp(&self, name: &str) -> Result<bool, StoreError> {
        let res = sqlx::query("DELETE FROM external_mcps WHERE name = ?")
            .bind(name)
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(res.rows_affected() > 0)
    }
}
