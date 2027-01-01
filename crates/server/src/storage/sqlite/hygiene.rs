//! 在线清理只回收空闲页与无引用附件。

use sqlx::SqlitePool;

use super::SqliteStore;
use super::codec::query_err;
use crate::storage::StoreError;

/// 每次仅处理调用开始时已有的空页，分批释放写锁，遇到其他写者直接让行。
async fn run_compact(pool: &SqlitePool) -> Result<(), StoreError> {
    let mut conn = pool.acquire().await.map_err(query_err)?;
    // 内存库没有可归还的磁盘空间，回收专用连接会销毁单连接内存库。
    let free: i64 = sqlx::query_scalar(
        "SELECT CASE WHEN file='' THEN 0 ELSE (SELECT freelist_count FROM pragma_freelist_count) END \
         FROM pragma_database_list WHERE name='main'",
    )
        .fetch_one(&mut *conn)
        .await
        .map_err(query_err)?;
    if free <= 0 {
        return Ok(());
    }
    // 只在本次回收连接禁用锁等待，连接随后关闭，不修改业务连接的超时。
    conn.close_on_drop();
    sqlx::query("PRAGMA busy_timeout=0")
        .execute(&mut *conn)
        .await
        .map_err(query_err)?;
    const PAGES: usize = 32;
    let sql = format!("PRAGMA incremental_vacuum({PAGES})");
    for _ in (0..free).step_by(PAGES) {
        if let Err(err) = sqlx::query(&sql).execute(&mut *conn).await {
            if err
                .as_database_error()
                .and_then(|e| e.code())
                .is_some_and(|code| matches!(code.as_ref(), "5" | "6" | "517"))
            {
                return Ok(());
            }
            return Err(query_err(err));
        }
        tokio::task::yield_now().await;
    }
    // 保留 SQLite 自动检查点，读写繁忙时不强求截断 WAL。
    sqlx::query("PRAGMA wal_checkpoint(PASSIVE)")
        .execute(&mut *conn)
        .await
        .map_err(query_err)?;
    Ok(())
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
    /// 分批回收空闲页：在同一把同步锁内原子校验 `!closing`、启动后台任务并登记句柄，
    /// 消除与 `close()` 之间的 TOCTOU 逃逸窗口，确保调用方取消或停机都不会引发锁外写库。
    pub async fn compact(&self) -> Result<(), StoreError> {
        let compact_guard = std::sync::Arc::clone(&self.compact_lock).lock_owned().await;
        if crate::util::lock_unpoisoned(&self.compact_state).closing {
            return Err(StoreError::Query("数据库正在关闭，拒绝执行压缩".into()));
        }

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
