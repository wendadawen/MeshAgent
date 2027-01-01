//! Link 凭证哈希与外部 MCP 持久化（已配对 Link 一律平等，不区分旧等级列）。

use mesh_protocol::{ExternalMcpServer, LinkInfo};
use sqlx::Row;

use super::SqliteStore;
use super::codec::{LINK_COLS, LINK_INFO_COLS, codec_err, is_unique_violation, query_err};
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
        let decoded = (|| {
            Ok::<_, sqlx::Error>(LinkInfo {
                id: row.try_get("id")?,
                name: row.try_get("name")?,
                last_seen_at: row.try_get("last_seen_at")?,
            })
        })();
        match decoded {
            Ok(info) => Ok(Some(info)),
            Err(err) => {
                tracing::warn!(link_id, "跳过列类型损坏的 Link 记录：{err}");
                Ok(None)
            }
        }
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
        let decoded = (|| {
            Ok::<_, sqlx::Error>(StoredLink {
                info: LinkInfo {
                    id: row.try_get("id")?,
                    name: row.try_get("name")?,
                    last_seen_at: row.try_get("last_seen_at")?,
                },
                token_hash: row.try_get("token_hash")?,
                paired_at: row.try_get("paired_at")?,
            })
        })();
        match decoded {
            Ok(link) => Ok(Some(link)),
            Err(err) => {
                tracing::warn!("跳过列类型损坏的 Link 鉴权记录：{err}");
                Ok(None)
            }
        }
    }

    pub async fn list_links(&self) -> Result<Vec<LinkInfo>, StoreError> {
        let sql = format!("SELECT {LINK_INFO_COLS} FROM links ORDER BY paired_at ASC");
        let rows = sqlx::query(&sql)
            .fetch_all(&self.pool)
            .await
            .map_err(query_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            // 逐行容错解码，单条损坏记录不得拖垮整表（BUG-356）。
            let decoded = (|| {
                Ok::<_, sqlx::Error>(LinkInfo {
                    id: row.try_get("id")?,
                    name: row.try_get("name")?,
                    last_seen_at: row.try_get("last_seen_at")?,
                })
            })();
            match decoded {
                Ok(info) => out.push(info),
                Err(err) => tracing::warn!("跳过损坏的 Link 记录：{err}"),
            }
        }
        Ok(out)
    }

    /// 返回全部未撤销 Link 的 `(link_id, token_hash)` 列表，供鉴权层构建常驻哈希索引（逐行容错）。
    pub async fn list_link_token_hashes(&self) -> Result<Vec<(String, String)>, StoreError> {
        let rows = sqlx::query("SELECT id, token_hash FROM links ORDER BY paired_at ASC")
            .fetch_all(&self.pool)
            .await
            .map_err(query_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            match (
                row.try_get::<String, _>("id"),
                row.try_get::<String, _>("token_hash"),
            ) {
                (Ok(id), Ok(hash)) => out.push((id, hash)),
                (Err(err), _) | (_, Err(err)) => {
                    tracing::warn!("跳过损坏的 Link 鉴权哈希记录：{err}");
                }
            }
        }
        Ok(out)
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

    /// 逐行容错反序列化外部 MCP 配置：单行类型损坏或 JSON 损坏仅记录告警并跳过（BUG-356）。
    pub async fn list_external_mcps(&self) -> Result<Vec<ExternalMcpServer>, StoreError> {
        let rows = sqlx::query("SELECT name, payload_json FROM external_mcps ORDER BY name ASC")
            .fetch_all(&self.pool)
            .await
            .map_err(query_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let (name, payload) = match (
                row.try_get::<String, _>("name"),
                row.try_get::<String, _>("payload_json"),
            ) {
                (Ok(n), Ok(p)) => (n, p),
                (Err(err), _) | (_, Err(err)) => {
                    tracing::warn!("跳过列类型损坏的外部 MCP 记录：{err}");
                    continue;
                }
            };
            match serde_json::from_str(&payload) {
                Ok(server) => out.push(server),
                Err(err) => {
                    tracing::warn!(mcp_name = %name, "跳过无法解码的外部 MCP 配置：{err}");
                }
            }
        }
        Ok(out)
    }

    pub async fn save_external_mcp(&self, mcp: &ExternalMcpServer) -> Result<(), StoreError> {
        let payload = serde_json::to_string(mcp).map_err(codec_err)?;
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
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
