//! 异步有界全文搜索索引工作器句柄：将 FTS5 写操作彻底移出全局 `publish_lock` 与启动阻塞窗口。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mesh_protocol::{Event, Session};
use sqlx::SqlitePool;
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot};

use super::search::format_session_meta;
use super::search_backfill::{
    BackfillState, RescanOutcome, handle_job, init_backfill, maybe_reset_backfill_marker,
    run_inprocess_rescan_outcome, step_backfill_chunk, wake_waiters,
};
use super::search_flags::WorkerFlags;

const JOB_QUEUE_CAP: usize = 1024;
const META_CACHE_CAP: usize = 2048;
const LIVE_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
const BACKFILL_FLUSH_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_DRAIN_GRACE: Duration = Duration::from_millis(200);
const BACKFILL_RETRY_INIT: Duration = Duration::from_millis(50);
const BACKFILL_RETRY_MAX: Duration = Duration::from_secs(2);

pub(super) enum SearchJob {
    Meta(String, String),
    DeleteSession(String),
    UserMessage(String, u64, String),
    TurnFinished(String, u64),
    Wake,
    Flush(bool, oneshot::Sender<()>),
}

/// 压缩期间暂停后台搜索写入的 RAII 守卫；释放时恢复写入并唤醒工作器。
pub(super) struct SearchPauseGuard {
    _gate: tokio::sync::OwnedMutexGuard<()>,
    flags: Arc<WorkerFlags>,
    notify: Arc<Notify>,
}

impl Drop for SearchPauseGuard {
    fn drop(&mut self) {
        self.flags
            .paused_for_compact
            .store(false, Ordering::Release);
        self.notify.notify_waiters();
    }
}

struct PauseFlagReset {
    flags: Arc<WorkerFlags>,
    notify: Arc<Notify>,
    armed: bool,
}

impl Drop for PauseFlagReset {
    fn drop(&mut self) {
        if self.armed {
            self.flags
                .paused_for_compact
                .store(false, Ordering::Release);
            self.notify.notify_waiters();
        }
    }
}

/// 归属单个 `SqliteStore` 的后台搜索索引句柄；`Drop` 时停止后续回填并关闭队列，
/// `shutdown()` 限时排空并在超时时强制 `abort()` 工作器，杜绝释放目录锁后锁外写库。
pub(super) struct SearchIndexer {
    tx: StdMutex<Option<mpsc::Sender<SearchJob>>>,
    handle: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    last_meta: Arc<StdMutex<HashMap<String, String>>>,
    cleared_children: Arc<StdMutex<HashSet<String>>>,
    flags: Arc<WorkerFlags>,
    write_gate: Arc<AsyncMutex<()>>,
    resume_notify: Arc<Notify>,
}

impl Drop for SearchIndexer {
    fn drop(&mut self) {
        self.flags.stop_backfill.store(true, Ordering::Release);
        self.resume_notify.notify_waiters();
        crate::util::lock_unpoisoned(&self.tx).take();
    }
}

impl SearchIndexer {
    fn from_parts(
        tx: Option<mpsc::Sender<SearchJob>>,
        handle: Option<tokio::task::JoinHandle<()>>,
        last_meta: Arc<StdMutex<HashMap<String, String>>>,
        cleared_children: Arc<StdMutex<HashSet<String>>>,
        flags: Arc<WorkerFlags>,
        write_gate: Arc<AsyncMutex<()>>,
        resume_notify: Arc<Notify>,
    ) -> Self {
        Self {
            tx: StdMutex::new(tx),
            handle: StdMutex::new(handle),
            last_meta,
            cleared_children,
            flags,
            write_gate,
            resume_notify,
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
            Arc::new(StdMutex::new(HashSet::new())),
            Arc::new(WorkerFlags::new(true)),
            Arc::new(AsyncMutex::new(())),
            Arc::new(Notify::new()),
        )
    }

    pub(super) fn spawn_with_cap(pool: SqlitePool, cap: usize) -> Self {
        let (tx, rx) = mpsc::channel(cap.max(1));
        let last_meta = Arc::new(StdMutex::new(HashMap::new()));
        let cleared_children = Arc::new(StdMutex::new(HashSet::new()));
        let flags = Arc::new(WorkerFlags::new(false));
        let write_gate = Arc::new(AsyncMutex::new(()));
        let resume_notify = Arc::new(Notify::new());
        let handle = tokio::spawn(run_worker(
            pool,
            rx,
            Arc::clone(&last_meta),
            Arc::clone(&cleared_children),
            Arc::clone(&flags),
            Arc::clone(&write_gate),
            Arc::clone(&resume_notify),
        ));
        Self::from_parts(
            Some(tx),
            Some(handle),
            last_meta,
            cleared_children,
            flags,
            write_gate,
            resume_notify,
        )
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
            Arc::new(StdMutex::new(HashSet::new())),
            Arc::new(WorkerFlags::new(false)),
            Arc::new(AsyncMutex::new(())),
            Arc::new(Notify::new()),
        )
    }

    /// 标记需要将新晋升顶层会话及其事件补建入全文搜索索引，并唤醒空闲中的工作器。
    pub(super) fn mark_events_dirty(&self) {
        self.flags.mark_events_dirty();
        if let Some(tx) = self.sender() {
            let _ = tx.try_send(SearchJob::Wake);
        }
    }

    /// 暂停后台搜索写入并等待当前在途 SQLite 写操作结束，避免压缩与 WAL 截断撞锁。
    pub(super) async fn pause_writes(&self) -> SearchPauseGuard {
        let mut reset = PauseFlagReset {
            flags: Arc::clone(&self.flags),
            notify: Arc::clone(&self.resume_notify),
            armed: true,
        };
        self.flags.paused_for_compact.store(true, Ordering::Release);
        let gate = Arc::clone(&self.write_gate).lock_owned().await;
        reset.armed = false;
        SearchPauseGuard {
            _gate: gate,
            flags: Arc::clone(&self.flags),
            notify: Arc::clone(&self.resume_notify),
        }
    }

    fn sender(&self) -> Option<mpsc::Sender<SearchJob>> {
        crate::util::lock_unpoisoned(&self.tx).clone()
    }

    fn mark_queue_dropped(&self, kind: &'static str, session_id: &str, is_event: bool) {
        if self.flags.mark_queue_dropped(is_event) {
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
        self.resume_notify.notify_waiters();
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

/// 在压缩暂停期间挂起后台 SQLite 写入；仅当“暂停中且正在停机”时返回 `None`，避免阻塞停机收尾。
async fn acquire_write_gate<'a>(
    gate: &'a AsyncMutex<()>,
    flags: &WorkerFlags,
    notify: &Notify,
) -> Option<tokio::sync::MutexGuard<'a, ()>> {
    loop {
        if flags.paused_for_compact.load(Ordering::Acquire) {
            if flags.stop_backfill.load(Ordering::Acquire) {
                return None;
            }
            let notified = notify.notified();
            if flags.paused_for_compact.load(Ordering::Acquire)
                && !flags.stop_backfill.load(Ordering::Acquire)
            {
                notified.await;
            }
            continue;
        }
        let guard = gate.lock().await;
        if flags.paused_for_compact.load(Ordering::Acquire) {
            drop(guard);
            continue;
        }
        return Some(guard);
    }
}

fn next_backoff(cur: Duration) -> Duration {
    cur.saturating_mul(2).min(BACKFILL_RETRY_MAX)
}

fn wake_all(backfill: &mut Option<BackfillState>, deferred: &mut Vec<oneshot::Sender<()>>) {
    if let Some(mut s) = backfill.take() {
        s.wake_waiters();
    }
    wake_waiters(deferred);
}

pub(super) async fn run_worker(
    pool: SqlitePool,
    mut rx: mpsc::Receiver<SearchJob>,
    last_meta: Arc<StdMutex<HashMap<String, String>>>,
    cleared_children: Arc<StdMutex<HashSet<String>>>,
    flags: Arc<WorkerFlags>,
    write_gate: Arc<AsyncMutex<()>>,
    resume_notify: Arc<Notify>,
) {
    let mut pending_sessions = HashSet::new();
    let mut deferred_waiters = Vec::new();
    let mut retry_backoff = BACKFILL_RETRY_INIT;
    let mut backfill = if flags.stop_backfill.load(Ordering::Acquire) {
        None
    } else if let Some(_g) = acquire_write_gate(&write_gate, &flags, &resume_notify).await {
        init_backfill(&pool).await.unwrap_or_else(|err| {
            tracing::warn!("初始化全文搜索后台回填失败，跳过历史回填: {err}");
            None
        })
    } else {
        None
    };

    loop {
        let backoff_wait;
        if backfill.is_some() {
            let mut disconnected = false;
            while let Ok(job) = match rx.try_recv() {
                Ok(j) => Ok(j),
                Err(mpsc::error::TryRecvError::Empty) => Err(()),
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    disconnected = true;
                    Err(())
                }
            } {
                let Some(_g) = acquire_write_gate(&write_gate, &flags, &resume_notify).await else {
                    disconnected = true;
                    break;
                };
                handle_job(
                    &pool,
                    job,
                    &mut backfill,
                    &mut deferred_waiters,
                    (&last_meta, &cleared_children),
                    &mut pending_sessions,
                    &flags,
                )
                .await;
                if backfill.is_none() {
                    break;
                }
            }
            let Some(state) = backfill.as_mut() else {
                if disconnected {
                    wake_waiters(&mut deferred_waiters);
                    break;
                }
                continue;
            };
            if state.done {
                if !flags.has_any_dirty() && !state.dropped_during_backfill {
                    wake_all(&mut backfill, &mut deferred_waiters);
                    retry_backoff = BACKFILL_RETRY_INIT;
                    continue;
                }
                state.done = false;
            }
            let dirty = match state.rescan_snapshot {
                Some(snap) => !flags.rescan_snapshot_matches(snap),
                None => flags.needs_backfill_reset() || flags.events_dropped(),
            };
            if dirty && flags.events_dropped() {
                state.dropped_during_backfill = true;
            }
            if disconnected || flags.stop_backfill.load(Ordering::Acquire) {
                wake_all(&mut backfill, &mut deferred_waiters);
                if disconnected {
                    break;
                }
                continue;
            }
            let Some(_g) = acquire_write_gate(&write_gate, &flags, &resume_notify).await else {
                wake_all(&mut backfill, &mut deferred_waiters);
                break;
            };
            if state.rescan_snapshot.is_none() && flags.needs_backfill_reset() {
                maybe_reset_backfill_marker(&pool, &flags).await;
            }
            match step_backfill_chunk(&pool, state, &flags).await {
                Ok(false) => {
                    retry_backoff = BACKFILL_RETRY_INIT;
                    drop(_g);
                    tokio::task::yield_now().await;
                    continue;
                }
                Ok(true) if !state.dropped_during_backfill && !flags.has_any_dirty() => {
                    wake_all(&mut backfill, &mut deferred_waiters);
                    retry_backoff = BACKFILL_RETRY_INIT;
                    continue;
                }
                Ok(true) => {
                    let prev_waiters = std::mem::take(&mut state.waiters);
                    let outcome = if flags.needs_inprocess_rescan()
                        && !flags.stop_backfill.load(Ordering::Acquire)
                    {
                        run_inprocess_rescan_outcome(&pool, &flags).await
                    } else {
                        RescanOutcome::MetaDoneOrRetry
                    };
                    match outcome {
                        RescanOutcome::Started(rescan_box) => {
                            let mut rescan = *rescan_box;
                            rescan.waiters.extend(prev_waiters);
                            rescan.waiters.append(&mut deferred_waiters);
                            backfill = Some(rescan);
                            retry_backoff = BACKFILL_RETRY_INIT;
                            continue;
                        }
                        RescanOutcome::EmptyConverged => {
                            if !flags.has_any_dirty() {
                                let mut all = prev_waiters;
                                wake_waiters(&mut all);
                                wake_waiters(&mut deferred_waiters);
                            } else {
                                deferred_waiters.extend(prev_waiters);
                            }
                            backfill = None;
                            retry_backoff = BACKFILL_RETRY_INIT;
                            continue;
                        }
                        RescanOutcome::MetaDoneOrRetry => {
                            deferred_waiters.extend(prev_waiters);
                            backfill = None;
                            if !flags.has_any_dirty() {
                                wake_waiters(&mut deferred_waiters);
                                retry_backoff = BACKFILL_RETRY_INIT;
                                continue;
                            }
                            backoff_wait = true;
                        }
                    }
                }
                Err(err) => {
                    // 保留 state（含 waiters 与游标进度），退避等待新事件或定时重试，绝不假成功放行。
                    tracing::warn!("分页回填全文搜索索引失败，保留进度与等待者重试: {err}");
                    backoff_wait = true;
                }
            }
        } else {
            let Some(_g) = acquire_write_gate(&write_gate, &flags, &resume_notify).await else {
                wake_waiters(&mut deferred_waiters);
                break;
            };
            maybe_reset_backfill_marker(&pool, &flags).await;
            if flags.needs_inprocess_rescan() && !flags.stop_backfill.load(Ordering::Acquire) {
                match run_inprocess_rescan_outcome(&pool, &flags).await {
                    RescanOutcome::Started(state_box) => {
                        let mut state = *state_box;
                        state.waiters.append(&mut deferred_waiters);
                        backfill = Some(state);
                        retry_backoff = BACKFILL_RETRY_INIT;
                        continue;
                    }
                    RescanOutcome::EmptyConverged => {
                        if !flags.has_any_dirty() {
                            wake_waiters(&mut deferred_waiters);
                            retry_backoff = BACKFILL_RETRY_INIT;
                        }
                    }
                    RescanOutcome::MetaDoneOrRetry => {}
                }
            }
            if !flags.has_any_dirty() {
                wake_waiters(&mut deferred_waiters);
                retry_backoff = BACKFILL_RETRY_INIT;
            }
            deferred_waiters.retain(|w| !w.is_closed());
            backoff_wait = (flags.has_any_dirty() || !deferred_waiters.is_empty())
                && !flags.stop_backfill.load(Ordering::Acquire);
        }

        deferred_waiters.retain(|w| !w.is_closed());
        let job = if backoff_wait {
            let wait = retry_backoff;
            retry_backoff = next_backoff(retry_backoff);
            match tokio::time::timeout(wait, rx.recv()).await {
                Ok(Some(job)) => job,
                Ok(None) => break,
                Err(_) => continue,
            }
        } else {
            let Some(job) = rx.recv().await else { break };
            job
        };
        let Some(_g) = acquire_write_gate(&write_gate, &flags, &resume_notify).await else {
            break;
        };
        handle_job(
            &pool,
            job,
            &mut backfill,
            &mut deferred_waiters,
            (&last_meta, &cleared_children),
            &mut pending_sessions,
            &flags,
        )
        .await;
    }

    wake_all(&mut backfill, &mut deferred_waiters);
    if !flags.paused_for_compact.load(Ordering::Acquire)
        && let Some(_g) = acquire_write_gate(&write_gate, &flags, &resume_notify).await
    {
        maybe_reset_backfill_marker(&pool, &flags).await;
    }
}
