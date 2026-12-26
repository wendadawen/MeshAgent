//! 异步有界全文搜索索引工作器：将 FTS5 写操作彻底移出全局 `publish_lock` 与启动阻塞窗口，
//! 并以可断点续传的分页批处理完成老库回填。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mesh_protocol::{Event, Session};
use sqlx::SqlitePool;
use tokio::sync::{mpsc, oneshot};

use super::codec::{as_i64, query_err};
use super::search::{
    BACKFILL_CURSOR_KEY, BACKFILL_DONE_KEY, BoundedText, MAX_INDEX_CHARS, collect_turn_text,
    format_session_meta, index_finished_turn_text, is_top_level_session, upsert_doc_tx,
};
use crate::storage::StoreError;

const JOB_QUEUE_CAP: usize = 1024;
const META_CACHE_CAP: usize = 2048;
const BACKFILL_CHUNK: i64 = 500;
const LIVE_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
const BACKFILL_FLUSH_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_DRAIN_GRACE: Duration = Duration::from_millis(200);

pub(super) enum SearchJob {
    Meta(String, String),
    UserMessage(String, u64, String),
    TurnFinished(String, u64),
    Flush(bool, oneshot::Sender<()>),
}

/// 归属单个 `SqliteStore` 的后台搜索索引句柄；`Drop` 时停止后续回填并关闭队列，
/// `shutdown()` 限时排空并在超时时强制 `abort()` 工作器，杜绝释放目录锁后锁外写库。
pub(super) struct SearchIndexer {
    tx: StdMutex<Option<mpsc::Sender<SearchJob>>>,
    handle: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    last_meta: StdMutex<HashMap<String, String>>,
    stop_backfill: Arc<AtomicBool>,
    needs_backfill_reset: Arc<AtomicBool>,
}

impl Drop for SearchIndexer {
    fn drop(&mut self) {
        self.stop_backfill.store(true, Ordering::Release);
        crate::util::lock_unpoisoned(&self.tx).take();
    }
}

impl SearchIndexer {
    fn from_raw(
        tx: mpsc::Sender<SearchJob>,
        handle: tokio::task::JoinHandle<()>,
        stop_backfill: Arc<AtomicBool>,
        needs_backfill_reset: Arc<AtomicBool>,
    ) -> Self {
        Self {
            tx: StdMutex::new(Some(tx)),
            handle: StdMutex::new(Some(handle)),
            last_meta: StdMutex::new(HashMap::new()),
            stop_backfill,
            needs_backfill_reset,
        }
    }

    pub(super) fn spawn(pool: SqlitePool) -> Self {
        Self::spawn_with_cap(pool, JOB_QUEUE_CAP)
    }

    /// 只读数据库专用空索引器：不启动后台写线程、不触碰 meta/FTS 表。
    pub(super) fn disabled() -> Self {
        Self {
            tx: StdMutex::new(None),
            handle: StdMutex::new(None),
            last_meta: StdMutex::new(HashMap::new()),
            stop_backfill: Arc::new(AtomicBool::new(true)),
            needs_backfill_reset: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn spawn_with_cap(pool: SqlitePool, cap: usize) -> Self {
        let (tx, rx) = mpsc::channel(cap.max(1));
        let stop = Arc::new(AtomicBool::new(false));
        let reset = Arc::new(AtomicBool::new(false));
        let handle = tokio::spawn(run_worker(pool, rx, Arc::clone(&stop), Arc::clone(&reset)));
        Self::from_raw(tx, handle, stop, reset)
    }

    #[cfg(test)]
    pub(super) fn from_test_parts(
        tx: mpsc::Sender<SearchJob>,
        handle: tokio::task::JoinHandle<()>,
    ) -> Self {
        Self::from_raw(
            tx,
            handle,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
    }

    fn sender(&self) -> Option<mpsc::Sender<SearchJob>> {
        crate::util::lock_unpoisoned(&self.tx).clone()
    }

    fn mark_queue_dropped(&self, kind: &'static str, session_id: &str) {
        if !self.needs_backfill_reset.swap(true, Ordering::AcqRel) {
            tracing::warn!(
                kind,
                session_id,
                "全文搜索索引队列已满，已丢弃实时索引并重置回填标记，下次启动将补建"
            );
        }
    }

    /// 仅当顶层会话标题或目录实际变化时入队（含清空标题时同步删旧索引），跳过高频状态/上下文更新。
    pub(super) fn enqueue_meta(&self, session: &Session) {
        if session.parent_id.is_some() {
            return;
        }
        let Some(tx) = self.sender() else {
            return;
        };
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
                self.mark_queue_dropped("meta", &session.id);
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
            self.mark_queue_dropped("event", sid);
        }
    }

    /// 有界等待已入队实时索引落库（发送与回执共享同一超时预算，队列满时绝不死等）。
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

    /// 停机收尾：停止继续开启新的历史回填分片，限时排空已入队实时索引并关闭通道等待工作器退出；
    /// 超时必须 `abort()` 工作器，彻底杜绝释放数据目录独占锁后仍发生后台写库。
    pub(super) async fn shutdown(&self) {
        self.shutdown_with_timeout(LIVE_FLUSH_TIMEOUT).await;
    }

    pub(super) async fn shutdown_with_timeout(&self, timeout: Duration) {
        self.stop_backfill.store(true, Ordering::Release);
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

struct BackfillState {
    top_ids: HashSet<String>,
    /// 从断点游标（`cursor > 0`）续传时可能存在跨分片未闭合回合的会话集合；
    /// 遇首个 `turn_finished` 时按库内真实起止边界完整重建正文，防止跨重启丢失前半段。
    dirty_after_resume: HashSet<String>,
    cursor: i64,
    buffers: HashMap<String, BoundedText>,
    waiters: Vec<oneshot::Sender<()>>,
    dropped_during_backfill: bool,
}

impl BackfillState {
    fn wake_waiters(&mut self) {
        for waiter in self.waiters.drain(..) {
            let _ = waiter.send(());
        }
    }
}

async fn run_worker(
    pool: SqlitePool,
    mut rx: mpsc::Receiver<SearchJob>,
    stop_backfill: Arc<AtomicBool>,
    needs_backfill_reset: Arc<AtomicBool>,
) {
    let mut backfill = if stop_backfill.load(Ordering::Acquire) {
        None
    } else {
        init_backfill(&pool).await.unwrap_or_else(|err| {
            tracing::warn!("初始化全文搜索后台回填失败，跳过历史回填: {err}");
            None
        })
    };

    loop {
        if let Some(state) = backfill.as_mut() {
            // 每推进一页回填前先排空全部在途实时任务，确保新消息和前台检索绝不被老库回填饿死。
            let mut disconnected = false;
            loop {
                match rx.try_recv() {
                    Ok(job) => {
                        handle_job(&pool, job, Some(&mut state.waiters), &needs_backfill_reset)
                            .await;
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if needs_backfill_reset.load(Ordering::Acquire) {
                state.dropped_during_backfill = true;
                maybe_reset_backfill_marker(&pool, &needs_backfill_reset).await;
            }
            if disconnected || stop_backfill.load(Ordering::Acquire) {
                state.wake_waiters();
                backfill = None;
                if disconnected {
                    break;
                }
                continue;
            }
            match step_backfill_chunk(&pool, state, &needs_backfill_reset).await {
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

        maybe_reset_backfill_marker(&pool, &needs_backfill_reset).await;
        let Some(job) = rx.recv().await else {
            break;
        };
        handle_job(&pool, job, None, &needs_backfill_reset).await;
    }

    maybe_reset_backfill_marker(&pool, &needs_backfill_reset).await;
}

async fn upsert_single_doc(
    pool: &SqlitePool,
    session_id: &str,
    source_key: &str,
    raw: &str,
) -> Result<(), StoreError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    upsert_doc_tx(&mut tx, session_id, source_key, raw).await?;
    tx.commit().await.map_err(query_err)?;
    Ok(())
}

async fn handle_job(
    pool: &SqlitePool,
    job: SearchJob,
    backfill_waiters: Option<&mut Vec<oneshot::Sender<()>>>,
    needs_backfill_reset: &AtomicBool,
) {
    match job {
        SearchJob::Meta(sid, raw) => {
            if let Err(err) = upsert_single_doc(pool, &sid, "meta", &raw).await {
                tracing::debug!(session_id = %sid, "异步更新会话搜索元数据失败: {err}");
            }
        }
        SearchJob::UserMessage(sid, seq, text) => {
            if is_top_level_session(pool, &sid).await
                && let Err(err) = upsert_single_doc(pool, &sid, &format!("msg:{seq}"), &text).await
            {
                tracing::debug!(session_id = %sid, seq, "异步索引用户消息失败: {err}");
            }
        }
        SearchJob::TurnFinished(sid, end_seq) => {
            if is_top_level_session(pool, &sid).await
                && let Err(err) = index_finished_turn_text(pool, &sid, end_seq).await
            {
                tracing::debug!(session_id = %sid, end_seq, "异步索引回合正文失败: {err}");
            }
        }
        SearchJob::Flush(wait_backfill, ack) => {
            maybe_reset_backfill_marker(pool, needs_backfill_reset).await;
            if wait_backfill && let Some(waiters) = backfill_waiters {
                waiters.push(ack);
            } else {
                let _ = ack.send(());
            }
        }
    }
}

async fn get_meta_opt(pool: &SqlitePool, key: &str) -> Result<Option<String>, StoreError> {
    let row: Option<(String,)> = sqlx::query_as("SELECT value FROM meta WHERE key = ?1")
        .bind(key)
        .fetch_optional(pool)
        .await
        .map_err(query_err)?;
    Ok(row.map(|(v,)| v))
}

async fn set_meta_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    key: &str,
    value: &str,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(&mut **tx)
    .await
    .map_err(query_err)?;
    Ok(())
}

async fn clear_backfill_markers_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
) -> Result<(), StoreError> {
    sqlx::query("DELETE FROM meta WHERE key IN (?1, ?2)")
        .bind(BACKFILL_DONE_KEY)
        .bind(BACKFILL_CURSOR_KEY)
        .execute(&mut **tx)
        .await
        .map_err(query_err)?;
    Ok(())
}

async fn maybe_reset_backfill_marker(pool: &SqlitePool, flag: &AtomicBool) {
    if !flag.swap(false, Ordering::AcqRel) {
        return;
    }
    let res: Result<(), StoreError> = async {
        let mut tx = pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        clear_backfill_markers_tx(&mut tx).await?;
        tx.commit().await.map_err(query_err)?;
        Ok(())
    }
    .await;
    if let Err(err) = res {
        flag.store(true, Ordering::Release);
        tracing::warn!("重置全文搜索回填标记失败: {err}");
    }
}

async fn init_backfill(pool: &SqlitePool) -> Result<Option<BackfillState>, StoreError> {
    if get_meta_opt(pool, BACKFILL_DONE_KEY).await?.as_deref() == Some("1") {
        return Ok(None);
    }
    let sessions: Vec<(String, String, String)> =
        sqlx::query_as("SELECT id, title, cwd FROM sessions WHERE parent_id IS NULL")
            .fetch_all(pool)
            .await
            .map_err(query_err)?;
    if sessions.is_empty() {
        let mut tx = pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        mark_backfill_done_tx(&mut tx).await?;
        tx.commit().await.map_err(query_err)?;
        return Ok(None);
    }
    let cursor = get_meta_opt(pool, BACKFILL_CURSOR_KEY)
        .await?
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    // 无论全新回填还是断点续传，均幂等刷新全部顶层会话 meta，防止续传或丢队后遗漏标题/路径索引。
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    for (id, title, cwd) in &sessions {
        upsert_doc_tx(&mut tx, id, "meta", &format_session_meta(title, cwd)).await?;
    }
    tx.commit().await.map_err(query_err)?;
    let top_ids: HashSet<String> = sessions.into_iter().map(|(id, _, _)| id).collect();
    let dirty_after_resume = if cursor > 0 {
        top_ids.clone()
    } else {
        HashSet::new()
    };
    Ok(Some(BackfillState {
        top_ids,
        dirty_after_resume,
        cursor,
        buffers: HashMap::new(),
        waiters: Vec::new(),
        dropped_during_backfill: false,
    }))
}

async fn step_backfill_chunk(
    pool: &SqlitePool,
    state: &mut BackfillState,
    needs_backfill_reset: &AtomicBool,
) -> Result<bool, StoreError> {
    let rows: Vec<(i64, Option<String>, String, String)> = sqlx::query_as(
        "SELECT seq, session_id, event_type, \
                CASE WHEN event_type IN ('user_message', 'user_steered', 'text_delta', 'stream_rollback') \
                     THEN payload_json ELSE '' END \
         FROM events \
         WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2",
    )
    .bind(state.cursor)
    .bind(BACKFILL_CHUNK)
    .fetch_all(pool)
    .await
    .map_err(query_err)?;

    let exhausted = (rows.len() as i64) < BACKFILL_CHUNK;
    let last_seq = rows.last().map_or(state.cursor, |(seq, _, _, _)| *seq);

    // 先在写事务外解析 JSON 并按分片直连连接池预取跨分片未闭合回合，再开 BEGIN IMMEDIATE 写 FTS，避免持写锁长扫。
    let mut docs: Vec<(String, String, String)> = Vec::new();
    for (seq, sid_opt, kind, json) in rows {
        let Some(sid) = sid_opt.as_deref().filter(|s| state.top_ids.contains(*s)) else {
            continue;
        };
        match kind.as_str() {
            "user_message" | "user_steered" => {
                if let Ok(Event::UserMessage { text, .. } | Event::UserSteered { text, .. }) =
                    serde_json::from_str::<Event>(&json)
                    && !text.trim().is_empty()
                {
                    docs.push((sid.to_owned(), format!("msg:{seq}"), text));
                }
            }
            "turn_started" => {
                state.dirty_after_resume.remove(sid);
                state.buffers.remove(sid);
            }
            "text_delta" => {
                if !state.dirty_after_resume.contains(sid)
                    && let Ok(Event::TextDelta { text }) = serde_json::from_str::<Event>(&json)
                {
                    state
                        .buffers
                        .entry(sid.to_owned())
                        .or_default()
                        .push_capped(&text, MAX_INDEX_CHARS);
                }
            }
            "stream_rollback" => {
                if !state.dirty_after_resume.contains(sid)
                    && let Ok(Event::StreamRollback { channel, chars }) =
                        serde_json::from_str::<Event>(&json)
                    && let Some(buf) = state.buffers.get_mut(sid)
                {
                    buf.rollback(channel, chars);
                }
            }
            "turn_finished" => {
                let text = if state.dirty_after_resume.remove(sid) {
                    state.buffers.remove(sid);
                    collect_turn_text(pool, sid, seq).await?
                } else {
                    state
                        .buffers
                        .remove(sid)
                        .map(BoundedText::into_string)
                        .unwrap_or_default()
                };
                if !text.trim().is_empty() {
                    docs.push((sid.to_owned(), format!("turn:{seq}"), text));
                }
            }
            _ => {}
        }
    }
    tokio::task::yield_now().await;

    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    for (sid, key, text) in &docs {
        upsert_doc_tx(&mut tx, sid, key, text).await?;
    }
    state.cursor = last_seq;
    if exhausted {
        if state.dropped_during_backfill || needs_backfill_reset.swap(false, Ordering::AcqRel) {
            clear_backfill_markers_tx(&mut tx).await?;
        } else {
            mark_backfill_done_tx(&mut tx).await?;
        }
    } else {
        let cursor_str = as_i64(last_seq.max(0) as u64, "cursor")?.to_string();
        set_meta_tx(&mut tx, BACKFILL_CURSOR_KEY, &cursor_str).await?;
    }
    tx.commit().await.map_err(query_err)?;
    Ok(exhausted)
}

async fn mark_backfill_done_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
) -> Result<(), StoreError> {
    clear_backfill_markers_tx(tx).await?;
    set_meta_tx(tx, BACKFILL_DONE_KEY, "1").await
}
