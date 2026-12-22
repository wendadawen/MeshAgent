//! 异步有界全文搜索索引工作器：将 FTS5 写操作彻底移出全局 `publish_lock` 与启动阻塞窗口，
//! 并以可断点续传的分页批处理完成老库回填。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use mesh_protocol::{Event, Session};
use sqlx::SqlitePool;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use super::codec::{as_i64, query_err};
use super::search::{
    BACKFILL_CURSOR_KEY, BACKFILL_DONE_KEY, MAX_INDEX_CHARS, apply_text_delta_capped,
    apply_text_rollback, format_session_meta, index_finished_turn_text, is_top_level_session,
    upsert_doc_tx,
};
use crate::storage::StoreError;

const JOB_QUEUE_CAP: usize = 1024;
const META_CACHE_CAP: usize = 2048;
const BACKFILL_CHUNK: i64 = 500;
const LIVE_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
const BACKFILL_FLUSH_TIMEOUT: Duration = Duration::from_secs(10);

enum SearchJob {
    Meta {
        session_id: String,
        raw: String,
    },
    UserMessage {
        session_id: String,
        seq: u64,
        text: String,
    },
    TurnFinished {
        session_id: String,
        end_seq: u64,
    },
    Flush {
        wait_backfill: bool,
        ack: oneshot::Sender<()>,
    },
}

/// 归属单个 `SqliteStore` 的后台搜索索引句柄；`Drop` 时自动中止后台任务，避免测试与多实例泄漏。
pub(super) struct SearchIndexer {
    tx: mpsc::Sender<SearchJob>,
    last_meta: StdMutex<HashMap<String, String>>,
    task: JoinHandle<()>,
}

impl Drop for SearchIndexer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SearchIndexer {
    pub(super) fn spawn(pool: SqlitePool) -> Self {
        let (tx, rx) = mpsc::channel(JOB_QUEUE_CAP);
        let task = tokio::spawn(run_worker(pool, rx));
        Self {
            tx,
            last_meta: StdMutex::new(HashMap::new()),
            task,
        }
    }

    /// 仅当顶层会话标题或目录实际变化时入队（非阻塞），跳过高频状态/上下文更新。
    pub(super) fn enqueue_meta(&self, session: &Session) {
        if session.parent_id.is_some() {
            return;
        }
        let raw = format_session_meta(&session.title, session.cwd.as_deref().unwrap_or(""));
        if raw.is_empty() {
            return;
        }
        if let Ok(mut cache) = self.last_meta.lock() {
            if cache.get(&session.id).is_some_and(|prev| prev == &raw) {
                return;
            }
            if cache.len() >= META_CACHE_CAP && !cache.contains_key(&session.id) {
                cache.clear();
            }
            cache.insert(session.id.clone(), raw.clone());
        }
        let _ = self.tx.try_send(SearchJob::Meta {
            session_id: session.id.clone(),
            raw,
        });
    }

    /// 非阻塞入队可搜索事件（仅用户消息与回合完成，绝不阻塞主写事务或 `publish_lock`）。
    pub(super) fn enqueue_event(&self, session_id: Option<&str>, seq: u64, event: &Event) {
        let Some(sid) = session_id else {
            return;
        };
        let job = match event {
            Event::UserMessage { text, .. } | Event::UserSteered { text, .. } => {
                if text.trim().is_empty() {
                    return;
                }
                SearchJob::UserMessage {
                    session_id: sid.to_owned(),
                    seq,
                    text: text.clone(),
                }
            }
            Event::TurnFinished { .. } => SearchJob::TurnFinished {
                session_id: sid.to_owned(),
                end_seq: seq,
            },
            _ => return,
        };
        let _ = self.tx.try_send(job);
    }

    /// 等待当前队列中已入队的实时索引写入落库（测试可显式等待老库回填收敛）。
    pub(super) async fn flush(&self, wait_backfill: bool) {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .tx
            .send(SearchJob::Flush {
                wait_backfill,
                ack: ack_tx,
            })
            .await
            .is_err()
        {
            return;
        }
        let timeout = if wait_backfill {
            BACKFILL_FLUSH_TIMEOUT
        } else {
            LIVE_FLUSH_TIMEOUT
        };
        let _ = tokio::time::timeout(timeout, ack_rx).await;
    }
}

struct BackfillState {
    top_ids: HashSet<String>,
    cursor: i64,
    buffers: HashMap<String, String>,
    waiters: Vec<oneshot::Sender<()>>,
}

async fn run_worker(pool: SqlitePool, mut rx: mpsc::Receiver<SearchJob>) {
    let mut backfill = match init_backfill(&pool).await {
        Ok(state) => state,
        Err(err) => {
            tracing::warn!("初始化全文搜索后台回填失败，跳过历史回填: {err}");
            None
        }
    };

    loop {
        if let Some(state) = backfill.as_mut() {
            // 每推进一页回填前先排空全部在途实时任务，确保新消息和前台检索绝不被老库回填饿死。
            while let Ok(job) = rx.try_recv() {
                handle_job(&pool, job, Some(&mut state.waiters)).await;
            }
            match step_backfill_chunk(&pool, state).await {
                Ok(true) => {
                    for waiter in state.waiters.drain(..) {
                        let _ = waiter.send(());
                    }
                    backfill = None;
                }
                Ok(false) => {
                    tokio::task::yield_now().await;
                }
                Err(err) => {
                    tracing::warn!("分页回填全文搜索索引失败，暂停本次回填: {err}");
                    for waiter in state.waiters.drain(..) {
                        let _ = waiter.send(());
                    }
                    backfill = None;
                }
            }
            continue;
        }

        let Some(job) = rx.recv().await else {
            break;
        };
        handle_job(&pool, job, None).await;
    }
}

async fn handle_job(
    pool: &SqlitePool,
    job: SearchJob,
    backfill_waiters: Option<&mut Vec<oneshot::Sender<()>>>,
) {
    match job {
        SearchJob::Meta { session_id, raw } => {
            let res: Result<(), StoreError> = async {
                let mut tx = pool
                    .begin_with("BEGIN IMMEDIATE")
                    .await
                    .map_err(query_err)?;
                upsert_doc_tx(&mut tx, &session_id, "meta", &raw).await?;
                tx.commit().await.map_err(query_err)?;
                Ok(())
            }
            .await;
            if let Err(err) = res {
                tracing::debug!(session_id = %session_id, "异步更新会话搜索元数据失败: {err}");
            }
        }
        SearchJob::UserMessage {
            session_id,
            seq,
            text,
        } => {
            if !is_top_level_session(pool, &session_id).await {
                return;
            }
            let res: Result<(), StoreError> = async {
                let mut tx = pool
                    .begin_with("BEGIN IMMEDIATE")
                    .await
                    .map_err(query_err)?;
                upsert_doc_tx(&mut tx, &session_id, &format!("msg:{seq}"), &text).await?;
                tx.commit().await.map_err(query_err)?;
                Ok(())
            }
            .await;
            if let Err(err) = res {
                tracing::debug!(session_id = %session_id, seq, "异步索引用户消息失败: {err}");
            }
        }
        SearchJob::TurnFinished {
            session_id,
            end_seq,
        } => {
            if !is_top_level_session(pool, &session_id).await {
                return;
            }
            if let Err(err) = index_finished_turn_text(pool, &session_id, end_seq).await {
                tracing::debug!(session_id = %session_id, end_seq, "异步索引回合正文失败: {err}");
            }
        }
        SearchJob::Flush { wait_backfill, ack } => {
            if wait_backfill && let Some(waiters) = backfill_waiters {
                waiters.push(ack);
            } else {
                let _ = ack.send(());
            }
        }
    }
}

async fn init_backfill(pool: &SqlitePool) -> Result<Option<BackfillState>, StoreError> {
    let done: Option<(String,)> = sqlx::query_as("SELECT value FROM meta WHERE key = ?1")
        .bind(BACKFILL_DONE_KEY)
        .fetch_optional(pool)
        .await
        .map_err(query_err)?;
    if done.as_ref().is_some_and(|(v,)| v == "1") {
        return Ok(None);
    }

    // 兼容从 v0.8.18~v0.8.22 升级：若 FTS5 已有全量数据而映射表为空，毫秒级补齐 rowid 映射并清掉历史 turn:open。
    let fts_has_rows: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM session_search_fts)")
        .fetch_one(pool)
        .await
        .map_err(query_err)?;
    let docs_has_rows: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM session_search_docs)")
        .fetch_one(pool)
        .await
        .map_err(query_err)?;
    let cursor_meta: Option<(String,)> = sqlx::query_as("SELECT value FROM meta WHERE key = ?1")
        .bind(BACKFILL_CURSOR_KEY)
        .fetch_optional(pool)
        .await
        .map_err(query_err)?;
    if fts_has_rows != 0 && docs_has_rows == 0 && cursor_meta.is_none() {
        let mut tx = pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        sqlx::query("DELETE FROM session_search_fts WHERE source_key = 'turn:open'")
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
        sqlx::query(
            "INSERT OR IGNORE INTO session_search_docs (doc_id, session_id, source_key) \
             SELECT rowid, session_id, source_key FROM session_search_fts",
        )
        .execute(&mut *tx)
        .await
        .map_err(query_err)?;
        mark_backfill_done_tx(&mut tx).await?;
        tx.commit().await.map_err(query_err)?;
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

    let cursor = cursor_meta
        .and_then(|(v,)| v.parse::<i64>().ok())
        .unwrap_or(0);
    if cursor == 0 {
        let mut tx = pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        for (id, title, cwd) in &sessions {
            let meta = format_session_meta(title, cwd);
            upsert_doc_tx(&mut tx, id, "meta", &meta).await?;
        }
        tx.commit().await.map_err(query_err)?;
    }
    let top_ids = sessions.into_iter().map(|(id, _, _)| id).collect();
    Ok(Some(BackfillState {
        top_ids,
        cursor,
        buffers: HashMap::new(),
        waiters: Vec::new(),
    }))
}

async fn step_backfill_chunk(
    pool: &SqlitePool,
    state: &mut BackfillState,
) -> Result<bool, StoreError> {
    let rows: Vec<(i64, Option<String>, String, String)> = sqlx::query_as(
        "SELECT seq, session_id, event_type, payload_json FROM events \
         WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2",
    )
    .bind(state.cursor)
    .bind(BACKFILL_CHUNK)
    .fetch_all(pool)
    .await
    .map_err(query_err)?;

    let exhausted = (rows.len() as i64) < BACKFILL_CHUNK;
    let last_seq = rows.last().map_or(state.cursor, |(seq, _, _, _)| *seq);

    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    for (seq, sid_opt, kind, json) in rows {
        let Some(sid) = sid_opt.as_deref() else {
            continue;
        };
        if !state.top_ids.contains(sid) {
            continue;
        }
        match kind.as_str() {
            "user_message" | "user_steered" => {
                if let Ok(Event::UserMessage { text, .. } | Event::UserSteered { text, .. }) =
                    serde_json::from_str::<Event>(&json)
                    && !text.trim().is_empty()
                {
                    upsert_doc_tx(&mut tx, sid, &format!("msg:{seq}"), &text).await?;
                }
            }
            "turn_started" => {
                state.buffers.remove(sid);
            }
            "text_delta" => {
                if let Ok(Event::TextDelta { text }) = serde_json::from_str::<Event>(&json) {
                    let buf = state.buffers.entry(sid.to_owned()).or_default();
                    apply_text_delta_capped(buf, &text, MAX_INDEX_CHARS);
                }
            }
            "stream_rollback" => {
                if let Ok(Event::StreamRollback { channel, chars }) =
                    serde_json::from_str::<Event>(&json)
                    && let Some(buf) = state.buffers.get_mut(sid)
                {
                    apply_text_rollback(buf, channel, chars);
                }
            }
            "turn_finished" => {
                if let Some(text) = state.buffers.remove(sid)
                    && !text.trim().is_empty()
                {
                    upsert_doc_tx(&mut tx, sid, &format!("turn:{seq}"), &text).await?;
                }
            }
            _ => {}
        }
    }
    state.cursor = last_seq;
    if exhausted {
        mark_backfill_done_tx(&mut tx).await?;
    } else {
        let cursor_str = as_i64(last_seq.max(0) as u64, "cursor")?.to_string();
        sqlx::query(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(BACKFILL_CURSOR_KEY)
        .bind(cursor_str)
        .execute(&mut *tx)
        .await
        .map_err(query_err)?;
    }
    tx.commit().await.map_err(query_err)?;
    Ok(exhausted)
}

async fn mark_backfill_done_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO meta (key, value) VALUES (?1, '1') \
         ON CONFLICT(key) DO UPDATE SET value = '1'",
    )
    .bind(BACKFILL_DONE_KEY)
    .execute(&mut **tx)
    .await
    .map_err(query_err)?;
    sqlx::query("DELETE FROM meta WHERE key = ?1")
        .bind(BACKFILL_CURSOR_KEY)
        .execute(&mut **tx)
        .await
        .map_err(query_err)?;
    Ok(())
}
