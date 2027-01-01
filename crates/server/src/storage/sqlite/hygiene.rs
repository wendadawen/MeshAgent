//! SQLite 数据卫生与空间回收：清理无效厂商僵尸会话及其孤儿记录，并支持 WAL 截断与库文件压缩。

use mesh_protocol::ProviderKind;
use sqlx::SqlitePool;

use super::SqliteStore;
use super::codec::query_err;
use crate::storage::StoreError;

/// 当前版本支持的全部有效 Agent 厂商标识（单一真源取自 `ProviderKind::as_str`）。
const VALID_PROVIDERS: [&str; 4] = [
    ProviderKind::Mock.as_str(),
    ProviderKind::Codex.as_str(),
    ProviderKind::Claude.as_str(),
    ProviderKind::Agy.as_str(),
];

/// 编译期穷尽守卫：若 `ProviderKind` 增减变体，此处将强制同步 `VALID_PROVIDERS`。
const fn _assert_provider_list_complete(kind: ProviderKind) {
    match kind {
        ProviderKind::Mock | ProviderKind::Codex | ProviderKind::Claude | ProviderKind::Agy => {}
    }
}

async fn table_exists(conn: &mut sqlx::SqliteConnection, name: &str) -> Result<bool, StoreError> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type IN ('table', 'view') AND name = ?)",
    )
    .bind(name)
    .fetch_one(conn)
    .await
    .map_err(query_err)
}

/// 在单个写事务内清除 `provider` 不属于当前有效 `ProviderKind` 的历史僵尸会话及其孤儿记录。
/// 删除前先解除健康子会话对失效父会话的 `parent_id` 引用，避免下次启动时被误判为孤儿子会话归档。
/// 返回 `(purged_sessions, detached_healthy_children)`。
pub(super) async fn purge_invalid_provider_sessions_pool(
    pool: &SqlitePool,
) -> Result<(u64, u64), StoreError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    let stale_ids: Vec<(String,)> =
        sqlx::query_as("SELECT id FROM sessions WHERE provider NOT IN (?, ?, ?, ?) AND NOT EXISTS(SELECT 1 FROM events WHERE session_id=sessions.id)")
            .bind(VALID_PROVIDERS[0])
            .bind(VALID_PROVIDERS[1])
            .bind(VALID_PROVIDERS[2])
            .bind(VALID_PROVIDERS[3])
            .fetch_all(&mut *tx)
            .await
            .map_err(query_err)?;
    if stale_ids.is_empty() {
        tx.commit().await.map_err(query_err)?;
        return Ok((0, 0));
    }

    let has_search_docs = table_exists(&mut tx, "session_search_docs").await?;
    let has_search_fts = has_search_docs && table_exists(&mut tx, "session_search_fts").await?;

    let mut purged: u64 = 0;
    let mut detached_children: u64 = 0;
    for (id,) in stale_ids {
        // 先解除仍健康子会话的失效 parent_id 关联，防止删父级触发清理 collab_turns 后子会话下次启动被误归档。
        let detached = sqlx::query(
            "UPDATE sessions SET parent_id = NULL \
             WHERE parent_id = ? AND provider IN (?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(VALID_PROVIDERS[0])
        .bind(VALID_PROVIDERS[1])
        .bind(VALID_PROVIDERS[2])
        .bind(VALID_PROVIDERS[3])
        .execute(&mut *tx)
        .await
        .map_err(query_err)?;
        detached_children = detached_children.saturating_add(detached.rows_affected());
        // 即使已有删会话级联触发器，显式清理仍可覆盖无触发器的最小表结构并杜绝孤儿行残留。
        sqlx::query("DELETE FROM events WHERE session_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
        sqlx::query("DELETE FROM collab_turns WHERE parent_id = ? OR child_id = ?")
            .bind(&id)
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
        if has_search_fts {
            sqlx::query(
                "DELETE FROM session_search_fts WHERE rowid IN ( \
                     SELECT doc_id FROM session_search_docs WHERE session_id = ? \
                 )",
            )
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
        }
        if has_search_docs {
            sqlx::query("DELETE FROM session_search_docs WHERE session_id = ?")
                .bind(&id)
                .execute(&mut *tx)
                .await
                .map_err(query_err)?;
        }
        let res = sqlx::query("DELETE FROM sessions WHERE id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
        purged = purged.saturating_add(res.rows_affected());
    }
    if detached_children > 0 {
        super::search::clear_backfill_markers_tx(&mut tx).await?;
    }
    tx.commit().await.map_err(query_err)?;
    Ok((purged, detached_children))
}

async fn checkpoint_wal_truncate(conn: &mut sqlx::SqliteConnection) -> Result<(), StoreError> {
    const MAX_ATTEMPTS: usize = 3;
    let mut last = (0i64, 0i64, 0i64);
    for attempt in 0..MAX_ATTEMPTS {
        let (busy, log, checkpointed): (i64, i64, i64) =
            sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
                .fetch_one(&mut *conn)
                .await
                .map_err(query_err)?;
        if busy == 0 {
            return Ok(());
        }
        last = (busy, log, checkpointed);
        if attempt + 1 < MAX_ATTEMPTS {
            // 有界短退避（20ms -> 35ms，单次不超过 50ms），给瞬态读快照收尾留出窗口。
            let backoff_ms = (20 + attempt as u64 * 15).min(50);
            tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
        }
    }
    Err(StoreError::Query(format!(
        "WAL 日志截断被并发读写阻塞 (busy={}, log={}, checkpointed={})，请稍后重试",
        last.0, last.1, last.2
    )))
}

async fn run_compact(pool: &SqlitePool) -> Result<(), StoreError> {
    let mut conn = pool.acquire().await.map_err(query_err)?;
    // 强制临时文件落盘，防止 VACUUM 期间 temp_store=MEMORY 引发 1x 库体积内存尖峰。
    sqlx::query("PRAGMA temp_store = FILE")
        .execute(&mut *conn)
        .await
        .map_err(query_err)?;
    // 先截断既有 WAL 并校验 busy==0，避免并发读取阻塞时仍执行胀盘的 VACUUM。
    checkpoint_wal_truncate(&mut conn).await?;

    // 先触发 schema cookie 校验，避免复用连接缓存旧的 auto_vacuum 值导致重复全量 VACUUM。
    let _: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master")
        .fetch_one(&mut *conn)
        .await
        .map_err(query_err)?;
    let freelist: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(&mut *conn)
        .await
        .map_err(query_err)?;
    if freelist <= 0 {
        return Ok(());
    }
    let auto_vacuum: i64 = sqlx::query_scalar("PRAGMA auto_vacuum")
        .fetch_one(&mut *conn)
        .await
        .map_err(query_err)?;
    if auto_vacuum == 2 {
        // 已启用 INCREMENTAL 模式时优先原地增量回收，避免 1.5–2x 临时盘与 WAL 膨胀。
        sqlx::query("PRAGMA incremental_vacuum")
            .execute(&mut *conn)
            .await
            .map_err(query_err)?;
    } else {
        sqlx::query("PRAGMA auto_vacuum = INCREMENTAL")
            .execute(&mut *conn)
            .await
            .map_err(query_err)?;
        sqlx::query("VACUUM")
            .execute(&mut *conn)
            .await
            .map_err(query_err)?;
    }
    checkpoint_wal_truncate(&mut conn).await
}

/// 以只读短连接读取 `data_dir/mesh.db` 中未归档的活跃会话 ID。
/// - 库文件与 WAL/SHM 均不存在（如纯内存模式）返回 `Some(空集合)`；
/// - 库文件存在但含软链、损坏、加锁或查询失败则返回 `None` 以触发保守清理。
pub(crate) async fn read_active_session_ids_readonly(
    data_dir: &std::path::Path,
) -> Option<std::collections::HashSet<String>> {
    let mut exists = [false; 3];
    for (idx, name) in ["mesh.db", "mesh.db-wal", "mesh.db-shm"].iter().enumerate() {
        exists[idx] =
            crate::fs_util::verify_single_link_regular_or_missing(&data_dir.join(name)).ok()?;
    }
    if !exists[0] {
        return (!exists[1] && !exists[2]).then(std::collections::HashSet::new);
    }
    let db = data_dir.join("mesh.db");
    let opts = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&db)
        .create_if_missing(false)
        .read_only(true)
        .busy_timeout(std::time::Duration::from_millis(500));
    let pool = SqlitePool::connect_with(opts).await.ok()?;
    let res: Result<Vec<String>, _> =
        sqlx::query_scalar("SELECT id FROM sessions WHERE archived = 0")
            .fetch_all(&pool)
            .await;
    pool.close().await;
    res.ok().map(|v| v.into_iter().collect())
}

/// `compact()` 与 `close()` 共享的原子启停状态（同一把 `Mutex` 消除 TOCTOU 逃逸窗口）。
#[derive(Default)]
pub(super) struct CompactState {
    pub(super) closing: bool,
    pub(super) handle: Option<tokio::task::JoinHandle<()>>,
}

impl SqliteStore {
    /// 彻底清除 `sessions` 表中 `provider` 不属于当前有效 `ProviderKind` 的历史僵尸行及其孤儿记录，
    /// 解除健康子会话的失效父引用，并紧接着回收孤儿外置图片附件。
    pub async fn purge_invalid_provider_sessions(&self) -> Result<u64, StoreError> {
        let (purged, detached_children) = purge_invalid_provider_sessions_pool(&self.pool).await?;
        if detached_children > 0 {
            self.search.mark_events_dirty();
        }
        if let Err(err) = self.prune_orphan_attachments().await {
            tracing::warn!(purged, "清理无效厂商会话后回收孤儿图片附件失败: {err}");
        }
        Ok(purged)
    }

    /// 安全压缩数据库并将 WAL 日志截断归零：在同一把同步锁内原子校验 `!closing`、启动后台任务并登记句柄，
    /// 消除与 `close()` 之间的 TOCTOU 逃逸窗口，确保调用方取消或停机都不会引发锁外写库。
    pub async fn compact(&self) -> Result<(), StoreError> {
        let compact_guard = std::sync::Arc::clone(&self.compact_lock).lock_owned().await;
        if crate::util::lock_unpoisoned(&self.compact_state).closing {
            return Err(StoreError::Query("数据库正在关闭，拒绝执行压缩".into()));
        }
        self.search.flush(false).await;
        let pause_guard = self.search.pause_writes().await;
        let pool = self.pool.clone();
        #[cfg(test)]
        let entered = std::sync::Arc::clone(&self.compact_entered);
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let mut state = crate::util::lock_unpoisoned(&self.compact_state);
            if state.closing {
                return Err(StoreError::Query("数据库正在关闭，拒绝执行压缩".into()));
            }
            let handle = tokio::spawn(async move {
                let _compact_guard = compact_guard;
                let _pause_guard = pause_guard;
                #[cfg(test)]
                entered.notify_waiters();
                let _ = tx.send(run_compact(&pool).await);
            });
            state.handle = Some(handle);
        }
        rx.await
            .map_err(|_| StoreError::Query("数据库压缩任务意外中断".into()))?
    }

    pub(super) async fn shutdown_compact(&self) {
        let handle = {
            let mut state = crate::util::lock_unpoisoned(&self.compact_state);
            state.closing = true;
            state.handle.take()
        };
        if let Some(mut handle) = handle
            && tokio::time::timeout(std::time::Duration::from_secs(5), &mut handle)
                .await
                .is_err()
        {
            tracing::warn!("停机等待后台压缩任务超时，已强制中止以避免释放目录锁后写库");
            handle.abort();
            let _ = tokio::time::timeout(std::time::Duration::from_millis(200), handle).await;
        }
    }
}

#[cfg(test)]
#[path = "hygiene_tests.rs"]
mod tests;
