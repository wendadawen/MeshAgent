//! SQLite 持久化核心：连接池生命周期、元数据与会话基础读写，其余领域查询下沉至子模块 `impl SqliteStore`。

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use mesh_protocol::{Event, EventEnvelope, Session, SessionSearchHit};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteSynchronous};

use crate::fs_util::{
    ensure_private_dir, precreate_private_file, tighten_private_file,
    verify_regular_file_or_missing,
};
use crate::storage::StoreError;

fn fs_err(err: impl std::fmt::Display) -> StoreError {
    StoreError::Query(format!("私有文件读写失败: {err}"))
}

mod attachments;
mod attachments_io;
mod codec;
mod collab;
mod links;
mod pages;
mod queries;
mod rows;
mod search;
mod search_worker;

use codec::{SESSION_COLS, SessionRow, decode_session_rows, like_pattern, query_err};

/// 基于 SQLite 的存储实现。
pub struct SqliteStore {
    pool: SqlitePool,
    attachments_dir: Option<PathBuf>,
    blob_tracker: attachments::BlobTracker,
    search: search_worker::SearchIndexer,
    #[cfg(test)]
    fail_append_event: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_touch_link: std::sync::atomic::AtomicBool,
}

impl SqliteStore {
    /// 打开数据目录下的 `mesh.db`，建连前无条件校验私有目录与数据库非软链，
    /// 核验 v4 版本或对空库原子建表，成功后开启 WAL 并收紧文件权限（`0o700`/`0o600`）。
    pub async fn open(data_dir: &Path) -> Result<Self, StoreError> {
        ensure_private_dir(data_dir).map_err(fs_err)?;
        let db_path = data_dir.join("mesh.db");
        let wal_path = data_dir.join("mesh.db-wal");
        let shm_path = data_dir.join("mesh.db-shm");
        let journal_path = data_dir.join("mesh.db-journal");
        let existed = verify_regular_file_or_missing(&db_path).map_err(fs_err)?;
        verify_regular_file_or_missing(&wal_path).map_err(fs_err)?;
        verify_regular_file_or_missing(&shm_path).map_err(fs_err)?;
        verify_regular_file_or_missing(&journal_path).map_err(fs_err)?;
        if !existed {
            precreate_private_file(&db_path).map_err(fs_err)?;
        }
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(false)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_millis(5000))
            .pragma("temp_store", "MEMORY")
            .pragma("cache_size", "-16000")
            .pragma("mmap_size", "268435456");
        let attachments_dir = data_dir.join("attachments");
        let store = Self::connect(options, false, Some(attachments_dir)).await?;
        ensure_private_dir(data_dir).map_err(fs_err)?;
        tighten_private_file(&db_path).map_err(fs_err)?;
        tighten_private_file(&wal_path).map_err(fs_err)?;
        tighten_private_file(&shm_path).map_err(fs_err)?;
        tighten_private_file(&journal_path).map_err(fs_err)?;
        // 启动时自动清理上次异常崩溃或事务回滚可能遗留的孤儿图片附件。
        if let Err(err) = store.prune_orphan_attachments().await {
            tracing::warn!("启动清理孤儿图片附件失败: {err}");
        }
        Ok(store)
    }

    /// 清理磁盘中已无任何持久化事件引用的孤儿外置图片附件，返回删除的文件数量。
    pub async fn prune_orphan_attachments(&self) -> Result<usize, StoreError> {
        let Some(dir) = self.attachments_dir.as_deref() else {
            return Ok(0);
        };
        attachments::prune_orphan_blobs(&self.pool, &self.blob_tracker, dir).await
    }

    /// 单连接内存库，供单元测试快速往返。
    pub async fn open_in_memory() -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")
            .map_err(|err| StoreError::Init(err.to_string()))?;
        Self::connect(options, true, None).await
    }

    async fn connect(
        options: SqliteConnectOptions,
        memory: bool,
        attachments_dir: Option<PathBuf>,
    ) -> Result<Self, StoreError> {
        // 单机 SQLite WAL 同时仅允许一路写事务，4 路连接即可打满并发读并避免多实例场景耗尽 macOS 默认 256 FD 软上限。
        let pool = SqlitePoolOptions::new()
            .max_connections(if memory { 1 } else { 4 })
            .connect_with(options)
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
        if let Err(err) = Self::prepare_pool(&pool, memory).await {
            pool.close().await;
            return Err(err);
        }
        let search = search_worker::SearchIndexer::spawn(pool.clone());
        Ok(Self {
            pool,
            attachments_dir,
            blob_tracker: attachments::BlobTracker::default(),
            search,
            #[cfg(test)]
            fail_append_event: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_touch_link: std::sync::atomic::AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_fail_append_event_for_test(&self, fail: bool) {
        self.fail_append_event
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn set_fail_touch_link_for_test(&self, fail: bool) {
        self.fail_touch_link
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    async fn prepare_pool(pool: &SqlitePool, memory: bool) -> Result<(), StoreError> {
        let mut conn = pool
            .acquire()
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
        codec::init_or_verify_schema(&mut conn).await?;
        if !memory {
            let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
                .fetch_one(&mut *conn)
                .await
                .map_err(|err| StoreError::Init(err.to_string()))?;
            if !mode.eq_ignore_ascii_case("wal") {
                let applied: String = sqlx::query_scalar("PRAGMA journal_mode = WAL")
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(|err| StoreError::Init(err.to_string()))?;
                if !applied.eq_ignore_ascii_case("wal") {
                    return Err(StoreError::Init(format!(
                        "无法启用 SQLite WAL 日志模式（当前为 {applied}）"
                    )));
                }
            }
        }
        drop(conn);
        codec::ensure_indexes(pool).await?;
        search::ensure_search_fts(pool).await?;
        Ok(())
    }

    /// 有界等待当前已入队的实时搜索索引落库。
    pub async fn flush_search(&self) {
        self.search.flush(false).await;
    }

    /// 停机收尾：暂停后续历史回填分片并冲刷在途实时索引，避免释放独占锁前丢尾部索引。
    pub(crate) async fn shutdown_search(&self) {
        self.search.shutdown().await;
    }

    pub async fn get_meta(&self, key: &str) -> Result<Option<String>, StoreError> {
        let row: Option<(String,)> = sqlx::query_as("SELECT value FROM meta WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(row.map(|item| item.0))
    }

    pub async fn set_meta(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.set_meta_batch(&[(key, value)]).await
    }

    pub async fn set_meta_batch(&self, pairs: &[(&str, &str)]) -> Result<(), StoreError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        for (key, value) in pairs {
            sqlx::query(
                "INSERT INTO meta (key, value) VALUES (?, ?) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .bind(key)
            .bind(value)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
        }
        tx.commit().await.map_err(query_err)?;
        Ok(())
    }

    pub async fn save_session(&self, session: &Session) -> Result<(), StoreError> {
        codec::write_session(&self.pool, session).await?;
        self.search.enqueue_meta(session);
        Ok(())
    }

    pub async fn search_sessions(
        &self,
        query: &str,
        include_archived: bool,
        limit: Option<u32>,
    ) -> Result<Vec<SessionSearchHit>, StoreError> {
        self.search.flush(false).await;
        search::search_sessions(&self.pool, query, include_archived, limit).await
    }

    #[cfg(test)]
    pub(crate) async fn wait_search_backfill(&self) {
        self.search.flush(true).await;
    }

    pub(super) fn enqueue_search_batch(&self, session: &Session, envelopes: &[EventEnvelope]) {
        self.search.enqueue_meta(session);
        for env in envelopes {
            self.search
                .enqueue_event(env.session_id.as_deref(), env.seq, &env.event);
        }
    }

    pub async fn session_exists(&self, session_id: &str) -> Result<bool, StoreError> {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?)")
            .bind(session_id)
            .fetch_one(&self.pool)
            .await
            .map_err(query_err)
    }

    pub async fn get_session(&self, session_id: &str) -> Result<Option<Session>, StoreError> {
        let sql = format!("SELECT {SESSION_COLS} FROM sessions WHERE id = ?");
        let row: Option<SessionRow> = sqlx::query_as(&sql)
            .bind(session_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(query_err)?;
        row.map(SessionRow::into_session).transpose()
    }

    pub async fn list_sessions(
        &self,
        include_archived: bool,
        query: Option<&str>,
    ) -> Result<Vec<Session>, StoreError> {
        let pattern = query
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(|text| like_pattern(&text.to_lowercase()));
        let sql = format!(
            "SELECT {SESSION_COLS} FROM sessions \
             WHERE (?1 <> 0 OR archived = 0) \
               AND (?2 IS NULL OR LOWER(title) LIKE ?2 ESCAPE '\\' OR LOWER(cwd) LIKE ?2 ESCAPE '\\') \
             ORDER BY updated_at DESC"
        );
        let rows = sqlx::query(&sql)
            .bind(i64::from(include_archived))
            .bind(pattern)
            .fetch_all(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(decode_session_rows(rows))
    }

    pub async fn append_event(
        &self,
        session_id: Option<&str>,
        event: Event,
    ) -> Result<EventEnvelope, StoreError> {
        #[cfg(test)]
        if self
            .fail_append_event
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(StoreError::Query("模拟 TurnFinished 写盘失败".into()));
        }
        let envelope = codec::write_event(
            &self.pool,
            &self.blob_tracker,
            self.attachments_dir.as_deref(),
            session_id,
            event,
        )
        .await?;
        self.search
            .enqueue_event(session_id, envelope.seq, &envelope.event);
        Ok(envelope)
    }
}

#[cfg(test)]
mod collab_tests;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod schema_tests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
