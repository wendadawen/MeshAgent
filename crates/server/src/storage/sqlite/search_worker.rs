//! 异步有界全文搜索索引工作器句柄：将 FTS5 写操作彻底移出全局 `publish_lock` 与启动阻塞窗口。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mesh_protocol::{Event, Session};
use sqlx::SqlitePool;
use tokio::sync::{mpsc, oneshot};

use super::search::format_session_meta;
use super::search_backfill::{
    WorkerFlags, handle_job, init_backfill, maybe_reset_backfill_marker, run_inprocess_rescan,
    step_backfill_chunk,
};

const JOB_QUEUE_CAP: usize = 1024;
const META_CACHE_CAP: usize = 2048;
const LIVE_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
const BACKFILL_FLUSH_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_DRAIN_GRACE: Duration = Duration::from_millis(200);

pub(super) enum SearchJob {
    Meta(String, String),
    DeleteSession(String),
    UserMessage(String, u64, String),
    TurnFinished(String, u64),
    Flush(bool, oneshot::Sender<()>),
}

/// 归属单个 `SqliteStore` 的后台搜索索引句柄；`Drop` 时停止后续回填并关闭队列，
/// `shutdown()` 限时排空并在超时时强制 `abort()` 工作器，杜绝释放目录锁后锁外写库。
pub(super) struct SearchIndexer {
    tx: StdMutex<Option<mpsc::Sender<SearchJob>>>,
    handle: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    last_meta: Arc<StdMutex<HashMap<String, String>>>,
    cleared_children: StdMutex<HashSet<String>>,
    flags: Arc<WorkerFlags>,
}

impl Drop for SearchIndexer {
    fn drop(&mut self) {
        self.flags.stop_backfill.store(true, Ordering::Release);
        crate::util::lock_unpoisoned(&self.tx).take();
    }
}

impl SearchIndexer {
    fn from_parts(
        tx: Option<mpsc::Sender<SearchJob>>,
        handle: Option<tokio::task::JoinHandle<()>>,
        last_meta: Arc<StdMutex<HashMap<String, String>>>,
        flags: Arc<WorkerFlags>,
    ) -> Self {
        Self {
            tx: StdMutex::new(tx),
            handle: StdMutex::new(handle),
            last_meta,
            cleared_children: StdMutex::new(HashSet::new()),
            flags,
        }
    }

    pub(super) fn spawn(pool: SqlitePool) -> Self {
        Self::spawn_with_cap(pool, JOB_QUEUE_CAP)
    }

    /// 只读数据库专用空索引器：不启动后台写线程、不触碰 meta/FTS 表。
    pub(super) fn disabled() -> Self {
        Self::from_parts(
            None,
            None,
            Arc::new(StdMutex::new(HashMap::new())),
            Arc::new(WorkerFlags::new(true)),
        )
    }

    pub(super) fn spawn_with_cap(pool: SqlitePool, cap: usize) -> Self {
        let (tx, rx) = mpsc::channel(cap.max(1));
        let last_meta = Arc::new(StdMutex::new(HashMap::new()));
        let flags = Arc::new(WorkerFlags::new(false));
        let handle = tokio::spawn(run_worker(
            pool,
            rx,
            Arc::clone(&last_meta),
            Arc::clone(&flags),
        ));
        Self::from_parts(Some(tx), Some(handle), last_meta, flags)
    }

    #[cfg(test)]
    pub(super) fn from_test_parts(
        tx: mpsc::Sender<SearchJob>,
        handle: tokio::task::JoinHandle<()>,
    ) -> Self {
        Self::from_parts(
            Some(tx),
            Some(handle),
            Arc::new(StdMutex::new(HashMap::new())),
            Arc::new(WorkerFlags::new(false)),
        )
    }

    fn sender(&self) -> Option<mpsc::Sender<SearchJob>> {
        crate::util::lock_unpoisoned(&self.tx).clone()
    }

    fn mark_queue_dropped(&self, kind: &'static str, session_id: &str, is_event: bool) {
        self.flags
            .needs_inprocess_rescan
            .store(true, Ordering::Release);
        if is_event {
            self.flags.events_dropped.store(true, Ordering::Release);
        }
        if !self.flags.needs_backfill_reset.swap(true, Ordering::AcqRel) {
            tracing::warn!(
                kind,
                session_id,
                "全文搜索索引队列已满，已重置回填标记并触发进程内补建"
            );
        }
    }

    /// 顶层会话标题或目录变化时入队；顶层会话转为子会话时同步清理残留幽灵索引（V50-298）。
    pub(super) fn enqueue_meta(&self, session: &Session) {
        let Some(tx) = self.sender() else {
            return;
        };
        if session.parent_id.is_some() {
            crate::util::lock_unpoisoned(&self.last_meta).remove(&session.id);
            let need_delete = {
                let mut cleared = crate::util::lock_unpoisoned(&self.cleared_children);
                if cleared.len() >= META_CACHE_CAP && !cleared.contains(&session.id) {
                    cleared.clear();
                }
                cleared.insert(session.id.clone())
            };
            if need_delete
                && matches!(
                    tx.try_send(SearchJob::DeleteSession(session.id.clone())),
                    Err(mpsc::error::TrySendError::Full(_))
                )
            {
                crate::util::lock_unpoisoned(&self.cleared_children).remove(&session.id);
                self.mark_queue_dropped("delete_session", &session.id, false);
            }
            return;
        }
        crate::util::lock_unpoisoned(&self.cleared_children).remove(&session.id);
        let raw = format_session_meta(&session.title, session.cwd.as_deref().unwrap_or(""));
        {
            let mut cache = crate::util::lock_unpoisoned(&self.last_meta);
            if cache.get(&session.id).is_some_and(|prev| prev == &raw) {
                return;
            }
            if cache.len() >= META_CACHE_CAP && !cache.contains_key(&session.id) {
                cache.clear();
            }
            cache.insert(session.id.clone(), raw.clone());
        }
        match tx.try_send(SearchJob::Meta(session.id.clone(), raw)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                crate::util::lock_unpoisoned(&self.last_meta).remove(&session.id);
                self.mark_queue_dropped("meta", &session.id, false);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                crate::util::lock_unpoisoned(&self.last_meta).remove(&session.id);
            }
        }
    }

    /// 非阻塞入队可搜索事件（仅用户消息与回合完成，绝不阻塞主写事务或 `publish_lock`）。
    pub(super) fn enqueue_event(&self, session_id: Option<&str>, seq: u64, event: &Event) {
        let (Some(sid), Some(tx)) = (session_id, self.sender()) else {
            return;
        };
        let job = match event {
            Event::UserMessage { text, .. } | Event::UserSteered { text, .. } => {
                if text.trim().is_empty() {
                    return;
                }
                SearchJob::UserMessage(sid.to_owned(), seq, text.clone())
            }
            Event::TurnFinished { .. } => SearchJob::TurnFinished(sid.to_owned(), seq),
            _ => return,
        };
        if matches!(tx.try_send(job), Err(mpsc::error::TrySendError::Full(_))) {
            self.mark_queue_dropped("event", sid, true);
        }
    }

    pub(super) async fn flush(&self, wait_backfill: bool) {
        let timeout = if wait_backfill {
            BACKFILL_FLUSH_TIMEOUT
        } else {
            LIVE_FLUSH_TIMEOUT
        };
        self.flush_with_timeout(wait_backfill, timeout).await;
    }

    pub(super) async fn flush_with_timeout(&self, wait_backfill: bool, timeout: Duration) {
        if let Some(tx) = self.sender() {
            send_flush(tx, wait_backfill, tokio::time::Instant::now() + timeout).await;
        }
    }

    pub(super) async fn shutdown(&self) {
        self.shutdown_with_timeout(LIVE_FLUSH_TIMEOUT).await;
    }

    pub(super) async fn shutdown_with_timeout(&self, timeout: Duration) {
        self.flags.stop_backfill.store(true, Ordering::Release);
        let tx = crate::util::lock_unpoisoned(&self.tx).take();
        let handle = crate::util::lock_unpoisoned(&self.handle).take();
        let deadline = tokio::time::Instant::now() + timeout;
        if let Some(tx) = tx {
            send_flush(tx, false, deadline).await;
        }
        if let Some(mut handle) = handle {
            let wait_until = deadline.max(tokio::time::Instant::now() + SHUTDOWN_DRAIN_GRACE);
            if tokio::time::timeout_at(wait_until, &mut handle)
                .await
                .is_err()
            {
                tracing::warn!("全文搜索索引工作器停机超时，已强制中止以避免释放目录锁后写库");
                handle.abort();
                let _ = tokio::time::timeout(SHUTDOWN_DRAIN_GRACE, handle).await;
            }
        }
    }
}

async fn send_flush(
    tx: mpsc::Sender<SearchJob>,
    wait_backfill: bool,
    deadline: tokio::time::Instant,
) {
    let (ack_tx, ack_rx) = oneshot::channel();
    let _ = tokio::time::timeout_at(deadline, async move {
        if tx
            .send(SearchJob::Flush(wait_backfill, ack_tx))
            .await
            .is_ok()
        {
            let _ = ack_rx.await;
        }
    })
    .await;
}

async fn run_worker(
    pool: SqlitePool,
    mut rx: mpsc::Receiver<SearchJob>,
    last_meta: Arc<StdMutex<HashMap<String, String>>>,
    flags: Arc<WorkerFlags>,
) {
    let mut pending_sessions: HashSet<String> = HashSet::new();
    let mut backfill = if flags.stop_backfill.load(Ordering::Acquire) {
        None
    } else {
        init_backfill(&pool).await.unwrap_or_else(|err| {
            tracing::warn!("初始化全文搜索后台回填失败，跳过历史回填: {err}");
            None
        })
    };

    loop {
        if let Some(state) = backfill.as_mut() {
            let mut disconnected = false;
            loop {
                match rx.try_recv() {
                    Ok(job) => {
                        handle_job(
                            &pool,
                            job,
                            Some(&mut state.waiters),
                            &last_meta,
                            &mut pending_sessions,
                            &flags,
                        )
                        .await;
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if flags.needs_backfill_reset.load(Ordering::Acquire) {
                state.dropped_during_backfill = true;
                maybe_reset_backfill_marker(&pool, &flags).await;
            }
            if disconnected || flags.stop_backfill.load(Ordering::Acquire) {
                state.wake_waiters();
                backfill = None;
                if disconnected {
                    break;
                }
                continue;
            }
            match step_backfill_chunk(&pool, state, &flags).await {
                Ok(false) => tokio::task::yield_now().await,
                res => {
                    if let Err(err) = res {
                        tracing::warn!("分页回填全文搜索索引失败，暂停本次回填: {err}");
                    }
                    state.wake_waiters();
                    backfill = None;
                }
            }
            continue;
        }

        maybe_reset_backfill_marker(&pool, &flags).await;
        if flags.needs_inprocess_rescan.load(Ordering::Acquire)
            && !flags.stop_backfill.load(Ordering::Acquire)
        {
            backfill = run_inprocess_rescan(&pool, &flags).await;
            if backfill.is_some() {
                continue;
            }
        }
        let Some(job) = rx.recv().await else {
            break;
        };
        handle_job(&pool, job, None, &last_meta, &mut pending_sessions, &flags).await;
    }

    maybe_reset_backfill_marker(&pool, &flags).await;
}
