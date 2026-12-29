//! SQLite 持久化核心：连接池生命周期、元数据与会话基础读写，其余领域查询下沉至子模块 `impl SqliteStore`。

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use mesh_protocol::{Event, EventEnvelope, Session, SessionSearchHit};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteSynchronous};

use crate::fs_util::{
    ensure_private_dir, precreate_private_file, tighten_private_file,
    verify_single_link_regular_or_missing,
};
use crate::storage::sqlite::hygiene::CompactState;

fn fs_err(err: impl std::fmt::Display) -> StoreError {
    StoreError::Query(format!("私有文件读写失败: {err}"))
}

use crate::storage::StoreError;

mod attachments;
mod attachments_io;
mod codec;
mod collab;
mod hygiene;
pub(crate) use hygiene::read_active_session_ids_readonly;
mod links;
mod pages;
mod queries;
mod recovery;
mod rows;
mod schema;
mod search;
mod search_backfill;
mod search_flags;
mod search_rescan;
mod search_tokens;
mod search_worker;

use codec::{SESSION_COLS, SessionRow, decode_session_rows, get_meta_lossy, query_err};

/// 数据库实例独占文件锁句柄；释放时显式调用 `unlock()`（`LOCK_UN`）再关闭 FD，
/// 避免 Unix 并发 `fork()`..`execve()` 短暂复制打开文件描述导致 `close()` 后 `flock` 残留。
struct DbLock(std::fs::File);

impl Drop for DbLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// 基于 SQLite 的存储实现。
pub struct SqliteStore {
    pool: SqlitePool,
    attachments_dir: Option<PathBuf>,
    blob_tracker: attachments::BlobTracker,
    search: search_worker::SearchIndexer,
    compact_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    compact_state: std::sync::Mutex<CompactState>,
    db_lock: std::sync::Mutex<Option<DbLock>>,
    #[cfg(test)]
    fail_append_event: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_touch_link: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    compact_entered: std::sync::Arc<tokio::sync::Notify>,
}

impl SqliteStore {
    /// 获取数据库级非阻塞独占文件锁（独立于 `hub.lock`），防止双 `SqliteStore` 并发打开同一目录误删在途附件。
    fn acquire_db_lock(data_dir: &Path) -> Result<DbLock, StoreError> {
        let lock_path = data_dir.join("mesh.db.lock");
        let before = match std::fs::symlink_metadata(&lock_path) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                crate::fs_util::verify_single_hardlink(&meta, &lock_path)
                    .map_err(|err| StoreError::Init(format!("校验数据库实例锁失败: {err}")))?;
                Some(meta)
            }
            Ok(_) => {
                return Err(StoreError::Init(
                    "校验数据库实例锁失败: 路径为符号链接或非普通文件".into(),
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(StoreError::Init(format!("校验数据库实例锁失败: {err}"))),
        };
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        crate::fs_util::apply_no_follow_nonblock(&mut options);
        let file = options
            .open(&lock_path)
            .map_err(|err| StoreError::Init(format!("打开数据库实例锁失败: {err}")))?;
        let meta = file
            .metadata()
            .map_err(|err| StoreError::Init(format!("读取数据库实例锁元数据失败: {err}")))?;
        if !meta.is_file() {
            return Err(StoreError::Init("数据库实例锁不是普通文件".into()));
        }
        crate::fs_util::verify_single_hardlink(&meta, &lock_path)
            .map_err(|err| StoreError::Init(format!("校验数据库实例锁失败: {err}")))?;
        if let Some(ref before_meta) = before
            && !crate::fs_util::same_file_identity(before_meta, &meta)
        {
            return Err(StoreError::Init("打开期间数据库实例锁身份发生变化".into()));
        }
        match file.try_lock() {
            Ok(()) => {
                let verify = (|| -> Result<(), StoreError> {
                    let after = std::fs::symlink_metadata(&lock_path).map_err(|err| {
                        StoreError::Init(format!("复核数据库实例锁元数据失败: {err}"))
                    })?;
                    if after.file_type().is_symlink() || !after.is_file() {
                        return Err(StoreError::Init("加锁后数据库实例锁不是普通文件".into()));
                    }
                    crate::fs_util::verify_single_hardlink(&after, &lock_path)
                        .map_err(|err| StoreError::Init(format!("校验数据库实例锁失败: {err}")))?;
                    if !crate::fs_util::same_file_identity(&meta, &after) {
                        return Err(StoreError::Init("加锁期间数据库实例锁身份发生变化".into()));
                    }
                    crate::fs_util::tighten_open_file(&file)
                        .map_err(|err| StoreError::Init(format!("收紧数据库实例锁权限失败: {err}")))
                })();
                if let Err(err) = verify {
                    let _ = file.unlock();
                    return Err(err);
                }
                Ok(DbLock(file))
            }
            Err(std::fs::TryLockError::WouldBlock) => Err(StoreError::Init(format!(
                "数据目录数据库已被另一个 SqliteStore 实例占用（{}），禁止并发打开",
                lock_path.display()
            ))),
            Err(std::fs::TryLockError::Error(err)) => {
                Err(StoreError::Init(format!("获取数据库实例锁失败: {err}")))
            }
        }
    }

    /// 建连前统一校验数据库主文件及 WAL/SHM/journal 均为非软链且单硬链普通文件（或不存在）。
    fn verify_db_files(data_dir: &Path) -> Result<bool, StoreError> {
        let existed =
            verify_single_link_regular_or_missing(&data_dir.join("mesh.db")).map_err(fs_err)?;
        for name in ["mesh.db-wal", "mesh.db-shm", "mesh.db-journal"] {
            verify_single_link_regular_or_missing(&data_dir.join(name)).map_err(fs_err)?;
        }
        Ok(existed)
    }

    /// 打开数据目录下的 `mesh.db`，建连前无条件校验私有目录、实例锁与数据库/附件目录非软链且单硬链，
    /// 核验 v4 版本与数据库完整性；只读库（`0o444`）以只读非 WAL 模式打开且不篡改权限。
    pub async fn open(data_dir: &Path) -> Result<Self, StoreError> {
        ensure_private_dir(data_dir).map_err(fs_err)?;
        let db_lock = Self::acquire_db_lock(data_dir)?;
        let db_path = data_dir.join("mesh.db");
        let wal_path = data_dir.join("mesh.db-wal");
        let shm_path = data_dir.join("mesh.db-shm");
        let journal_path = data_dir.join("mesh.db-journal");
        let existed = Self::verify_db_files(data_dir)?;
        let attachments_dir = data_dir.join("attachments");
        attachments_io::verify_real_dir_or_missing(&attachments_dir)
            .map_err(|err| StoreError::Init(format!("校验附件目录失败: {err}")))?;
        let read_only = existed
            && std::fs::symlink_metadata(&db_path)
                .map_err(fs_err)?
                .permissions()
                .readonly();
        if !existed {
            precreate_private_file(&db_path).map_err(fs_err)?;
        }
        let options = if read_only {
            SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(false)
                .read_only(true)
                .busy_timeout(Duration::from_millis(5000))
        } else {
            SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(false)
                .synchronous(SqliteSynchronous::Normal)
                .busy_timeout(Duration::from_millis(5000))
                .pragma("temp_store", "FILE")
                .pragma("cache_size", "-16000")
                .pragma("mmap_size", "268435456")
        };
        let store = Self::connect(
            options,
            false,
            read_only,
            Some(attachments_dir),
            Some(db_lock),
        )
        .await?;
        if !read_only {
            ensure_private_dir(data_dir).map_err(fs_err)?;
            tighten_private_file(&db_path).map_err(fs_err)?;
            tighten_private_file(&wal_path).map_err(fs_err)?;
            tighten_private_file(&shm_path).map_err(fs_err)?;
            tighten_private_file(&journal_path).map_err(fs_err)?;
            // 先清理历史已移除厂商的僵尸会话及关联事件，再回收因此失去引用的孤儿图片附件。
            match hygiene::purge_invalid_provider_sessions_pool(&store.pool).await {
                Ok((0, 0)) => {}
                Ok((purged, detached_children)) => {
                    if detached_children > 0 {
                        store.search.mark_events_dirty();
                    }
                    tracing::info!(
                        purged,
                        detached_children,
                        "已自动清理无效厂商历史会话及关联孤儿记录"
                    );
                }
                Err(err) => {
                    tracing::warn!("启动清理无效厂商历史会话失败: {err}");
                }
            }
            // 启动时自动清理上次异常崩溃或事务回滚可能遗留的孤儿图片附件。
            if let Err(err) = store.prune_orphan_attachments().await {
                tracing::warn!("启动清理孤儿图片附件失败: {err}");
            }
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
        Self::connect(options, true, false, None, None).await
    }

    /// 以只读模式打开已有 `mesh.db`（不占用写锁且不启动搜索后台线程），供只读诊断与并发核验使用。
    pub async fn open_readonly(data_dir: &Path) -> Result<Self, StoreError> {
        let db_path = data_dir.join("mesh.db");
        let existed = Self::verify_db_files(data_dir)?;
        if !existed {
            return Err(StoreError::Init(format!(
                "只读打开失败，数据库不存在: {}",
                db_path.display()
            )));
        }
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(false)
            .read_only(true)
            .busy_timeout(Duration::from_millis(5000));
        Self::connect(options, false, true, None, None).await
    }

    async fn connect(
        options: SqliteConnectOptions,
        memory: bool,
        read_only: bool,
        attachments_dir: Option<PathBuf>,
        db_lock: Option<DbLock>,
    ) -> Result<Self, StoreError> {
        // 单机 SQLite WAL 同时仅允许一路写事务，4 路连接即可打满并发读并避免多实例场景耗尽 macOS 默认 256 FD 软上限。
        let pool = SqlitePoolOptions::new()
            .max_connections(if memory { 1 } else { 4 })
            .connect_with(options)
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
        if let Err(err) = Self::prepare_pool(&pool, memory, read_only).await {
            pool.close().await;
            return Err(err);
        }
        let search = if read_only {
            search_worker::SearchIndexer::disabled()
        } else {
            search_worker::SearchIndexer::spawn(pool.clone())
        };
        Ok(Self {
            pool,
            attachments_dir,
            blob_tracker: attachments::BlobTracker::default(),
            search,
            compact_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            compact_state: std::sync::Mutex::new(CompactState::default()),
            db_lock: std::sync::Mutex::new(db_lock),
            #[cfg(test)]
            fail_append_event: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_touch_link: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            compact_entered: std::sync::Arc::new(tokio::sync::Notify::new()),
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

    async fn prepare_pool(
        pool: &SqlitePool,
        memory: bool,
        read_only: bool,
    ) -> Result<(), StoreError> {
        let mut conn = pool
            .acquire()
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
        codec::init_or_verify_schema(&mut conn, read_only).await?;
        if !memory {
            codec::verify_integrity(&mut conn).await?;
        }
        if !memory && !read_only {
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
        if !read_only {
            codec::ensure_indexes(pool).await?;
            search::ensure_search_fts(pool).await?;
        }
        Ok(())
    }

    /// 有界等待当前已入队的实时搜索索引落库。
    pub async fn flush_search(&self) {
        self.search.flush(false).await;
    }

    /// 停机收尾：暂停后续历史回填分片并冲刷在途实时索引，供单测停索引后继续查库校验。
    #[cfg(test)]
    pub(crate) async fn shutdown_search(&self) {
        self.search.shutdown().await;
    }

    /// 服务彻底停机或集成测试移交库锁前调用：先结束后台压缩任务并优雅排空关闭后台搜索工作器，
    /// 再关闭 SQLite 连接池，最后释放数据库实例锁（`db_lock`），防止释放锁后后台任务并发写库。
    pub async fn close(&self) {
        self.shutdown_compact().await;
        self.search.shutdown().await;
        self.pool.close().await;
        let _ = crate::util::lock_unpoisoned(&self.db_lock).take();
    }

    pub async fn get_meta(&self, key: &str) -> Result<Option<String>, StoreError> {
        get_meta_lossy(&self.pool, key).await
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
        if session.agent_models.is_empty() {
            codec::write_session(&self.pool, session).await?;
        } else {
            let mut tx = self
                .pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(query_err)?;
            codec::write_session_tx(&mut tx, session).await?;
            tx.commit().await.map_err(query_err)?;
        }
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
        let needle = query
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_lowercase);
        let sql = format!(
            "SELECT {SESSION_COLS} FROM sessions \
             WHERE (?1 <> 0 OR archived = 0) \
             ORDER BY updated_at DESC"
        );
        let rows = sqlx::query(&sql)
            .bind(i64::from(include_archived))
            .fetch_all(&self.pool)
            .await
            .map_err(query_err)?;
        let sessions = decode_session_rows(rows);
        let Some(needle) = needle else {
            return Ok(sessions);
        };
        Ok(sessions
            .into_iter()
            .filter(|session| {
                session.title.to_lowercase().contains(&needle)
                    || session
                        .cwd
                        .as_deref()
                        .is_some_and(|cwd| cwd.to_lowercase().contains(&needle))
            })
            .collect())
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
mod recovery_extra_tests;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod schema_hardening_tests;
#[cfg(test)]
mod schema_tests;
#[cfg(test)]
mod search_convergence_tests;
#[cfg(test)]
mod search_hardening_tests;
#[cfg(test)]
mod search_rescan_tests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
