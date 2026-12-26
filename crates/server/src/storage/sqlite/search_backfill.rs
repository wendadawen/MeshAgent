//! 全文搜索后台回填状态机、单会话补建、溢出自愈与实时任务执行。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};

use mesh_protocol::Event;
use sqlx::{Row, SqlitePool};
use tokio::sync::oneshot;

use super::codec::{as_i64, get_meta_lossy, query_err};
use super::search::{
    BACKFILL_CURSOR_KEY, BACKFILL_DONE_KEY, BoundedText, MAX_INDEX_CHARS, SessionScope,
    collect_turn_text, delete_session_docs, format_session_meta, index_finished_turn_text,
    session_scope, upsert_doc_tx,
};
use super::search_worker::SearchJob;
use crate::storage::StoreError;

const PENDING_SESSIONS_CAP: usize = 512;
const BACKFILL_CHUNK: i64 = 500;

pub(super) struct WorkerFlags {
    pub(super) stop_backfill: AtomicBool,
    pub(super) needs_backfill_reset: AtomicBool,
    pub(super) needs_inprocess_rescan: AtomicBool,
    pub(super) events_dropped: AtomicBool,
}

impl WorkerFlags {
    pub(super) fn new(stopped: bool) -> Self {
        Self {
            stop_backfill: AtomicBool::new(stopped),
            needs_backfill_reset: AtomicBool::new(false),
            needs_inprocess_rescan: AtomicBool::new(false),
            events_dropped: AtomicBool::new(false),
        }
    }
}

pub(super) struct BackfillState {
    pub(super) top_ids: HashSet<String>,
    pub(super) dirty_after_resume: HashSet<String>,
    pub(super) cursor: i64,
    pub(super) buffers: HashMap<String, BoundedText>,
    pub(super) waiters: Vec<oneshot::Sender<()>>,
    pub(super) dropped_during_backfill: bool,
}

impl BackfillState {
    pub(super) fn wake_waiters(&mut self) {
        for waiter in self.waiters.drain(..) {
            let _ = waiter.send(());
        }
    }
}

/// 进程内溢出自愈：刷新所有顶层会话 meta（如 1500 并发创建丢尾），并在发生事件丢弃且库非空时重启回填。
pub(super) async fn run_inprocess_rescan(
    pool: &SqlitePool,
    flags: &WorkerFlags,
) -> Option<BackfillState> {
    if !flags.needs_inprocess_rescan.swap(false, Ordering::AcqRel) {
        return None;
    }
    let sessions: Vec<(String, String, String)> =
        match sqlx::query_as("SELECT id, title, cwd FROM sessions WHERE parent_id IS NULL")
            .fetch_all(pool)
            .await
        {
            Ok(rows) => rows,
            Err(err) => {
                flags.needs_inprocess_rescan.store(true, Ordering::Release);
                tracing::warn!("进程内补建搜索元数据查询失败: {err}");
                return None;
            }
        };
    if sessions.is_empty() {
        return None;
    }
    if let Err(err) = upsert_meta_batch(pool, &sessions).await {
        flags.needs_inprocess_rescan.store(true, Ordering::Release);
        tracing::warn!("进程内补建搜索元数据写入失败: {err}");
        return None;
    }
    if flags.events_dropped.swap(false, Ordering::AcqRel) {
        let top_ids: HashSet<String> = sessions.into_iter().map(|(id, _, _)| id).collect();
        return Some(BackfillState {
            top_ids,
            dirty_after_resume: HashSet::new(),
            cursor: 0,
            buffers: HashMap::new(),
            waiters: Vec::new(),
            dropped_during_backfill: false,
        });
    }
    None
}

async fn upsert_meta_batch(
    pool: &SqlitePool,
    sessions: &[(String, String, String)],
) -> Result<(), StoreError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    for (id, title, cwd) in sessions {
        upsert_doc_tx(&mut tx, id, "meta", &format_session_meta(title, cwd)).await?;
    }
    tx.commit().await.map_err(query_err)?;
    Ok(())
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

fn evict_failed_meta(cache: &StdMutex<HashMap<String, String>>, sid: &str, failed_raw: &str) {
    let mut guard = crate::util::lock_unpoisoned(cache);
    if guard.get(sid).is_some_and(|v| v == failed_raw) {
        guard.remove(sid);
    }
}

/// 补建单个会话先于 `save_session` 写入的历史可搜索事件，确保 `flush_search()` 返回前立即可查。
async fn backfill_single_session_events(pool: &SqlitePool, sid: &str) -> Result<(), StoreError> {
    let mut cursor = 0i64;
    let mut buf = BoundedText::default();
    let mut docs = Vec::new();
    loop {
        let rows = sqlx::query(
            "SELECT seq, event_type, payload_json FROM events \
             WHERE session_id = ?1 AND seq > ?2 ORDER BY seq ASC LIMIT ?3",
        )
        .bind(sid)
        .bind(cursor)
        .bind(BACKFILL_CHUNK)
        .fetch_all(pool)
        .await
        .map_err(query_err)?;
        let exhausted = (rows.len() as i64) < BACKFILL_CHUNK;
        for row in rows {
            let Ok(seq) = row.try_get::<i64, _>("seq") else {
                continue;
            };
            cursor = seq;
            let (Ok(kind), Ok(json)) = (
                row.try_get::<String, _>("event_type"),
                row.try_get::<String, _>("payload_json"),
            ) else {
                continue;
            };
            match kind.as_str() {
                "user_message" | "user_steered" => {
                    if let Ok(Event::UserMessage { text, .. } | Event::UserSteered { text, .. }) =
                        serde_json::from_str::<Event>(&json)
                        && !text.trim().is_empty()
                    {
                        docs.push((format!("msg:{seq}"), text));
                    }
                }
                "turn_started" => buf = BoundedText::default(),
                "text_delta" => {
                    if let Ok(Event::TextDelta { text }) = serde_json::from_str::<Event>(&json) {
                        buf.push_capped(&text, MAX_INDEX_CHARS);
                    }
                }
                "stream_rollback" => {
                    if let Ok(Event::StreamRollback { channel, chars }) =
                        serde_json::from_str::<Event>(&json)
                    {
                        buf.rollback(channel, chars);
                    }
                }
                "turn_finished" => {
                    let text = std::mem::take(&mut buf).into_string();
                    if !text.trim().is_empty() {
                        docs.push((format!("turn:{seq}"), text));
                    }
                }
                _ => {}
            }
        }
        if exhausted {
            break;
        }
    }
    if docs.is_empty() {
        return Ok(());
    }
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    for (key, text) in &docs {
        upsert_doc_tx(&mut tx, sid, key, text).await?;
    }
    tx.commit().await.map_err(query_err)?;
    Ok(())
}

pub(super) async fn handle_job(
    pool: &SqlitePool,
    job: SearchJob,
    backfill_waiters: Option<&mut Vec<oneshot::Sender<()>>>,
    last_meta: &StdMutex<HashMap<String, String>>,
    pending_sessions: &mut HashSet<String>,
    flags: &WorkerFlags,
) {
    match job {
        SearchJob::Meta(sid, raw) => {
            if let Err(err) = upsert_single_doc(pool, &sid, "meta", &raw).await {
                tracing::warn!(session_id = %sid, "异步更新会话搜索元数据失败，已清除缓存并标记回填: {err}");
                evict_failed_meta(last_meta, &sid, &raw);
                flags.needs_backfill_reset.store(true, Ordering::Release);
                flags.needs_inprocess_rescan.store(true, Ordering::Release);
            } else if pending_sessions.remove(&sid)
                && let Err(err) = backfill_single_session_events(pool, &sid).await
            {
                tracing::warn!(session_id = %sid, "补建先于会话创建的事件索引失败: {err}");
                flags.events_dropped.store(true, Ordering::Release);
                flags.needs_backfill_reset.store(true, Ordering::Release);
                flags.needs_inprocess_rescan.store(true, Ordering::Release);
            }
        }
        SearchJob::DeleteSession(sid) => {
            pending_sessions.remove(&sid);
            if let Err(err) = delete_session_docs(pool, &sid).await {
                tracing::warn!(session_id = %sid, "清理转为子会话的残留搜索索引失败: {err}");
            }
        }
        SearchJob::UserMessage(sid, seq, text) => match session_scope(pool, &sid).await {
            SessionScope::TopLevel => {
                if let Err(err) = upsert_single_doc(pool, &sid, &format!("msg:{seq}"), &text).await
                {
                    tracing::warn!(session_id = %sid, seq, "异步索引用户消息失败，已标记回填: {err}");
                    flags.needs_backfill_reset.store(true, Ordering::Release);
                    flags.events_dropped.store(true, Ordering::Release);
                    flags.needs_inprocess_rescan.store(true, Ordering::Release);
                }
            }
            SessionScope::Missing => {
                if pending_sessions.len() < PENDING_SESSIONS_CAP {
                    pending_sessions.insert(sid);
                }
                flags.needs_backfill_reset.store(true, Ordering::Release);
            }
            SessionScope::Child => {}
        },
        SearchJob::TurnFinished(sid, end_seq) => match session_scope(pool, &sid).await {
            SessionScope::TopLevel => {
                if let Err(err) = index_finished_turn_text(pool, &sid, end_seq).await {
                    tracing::warn!(session_id = %sid, end_seq, "异步索引回合正文失败，已标记回填: {err}");
                    flags.needs_backfill_reset.store(true, Ordering::Release);
                    flags.events_dropped.store(true, Ordering::Release);
                    flags.needs_inprocess_rescan.store(true, Ordering::Release);
                }
            }
            SessionScope::Missing => {
                if pending_sessions.len() < PENDING_SESSIONS_CAP {
                    pending_sessions.insert(sid);
                }
                flags.needs_backfill_reset.store(true, Ordering::Release);
            }
            SessionScope::Child => {}
        },
        SearchJob::Flush(wait_backfill, ack) => {
            maybe_reset_backfill_marker(pool, flags).await;
            if flags.needs_inprocess_rescan.load(Ordering::Acquire)
                && !flags.stop_backfill.load(Ordering::Acquire)
                && let Some(mut rescan_state) = run_inprocess_rescan(pool, flags).await
            {
                while !matches!(
                    step_backfill_chunk(pool, &mut rescan_state, flags).await,
                    Ok(true) | Err(_)
                ) {
                    if flags.stop_backfill.load(Ordering::Acquire) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }
            if wait_backfill && let Some(waiters) = backfill_waiters {
                waiters.push(ack);
            } else {
                let _ = ack.send(());
            }
        }
    }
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

pub(super) async fn maybe_reset_backfill_marker(pool: &SqlitePool, flags: &WorkerFlags) {
    if !flags.needs_backfill_reset.swap(false, Ordering::AcqRel) {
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
        flags.needs_backfill_reset.store(true, Ordering::Release);
        tracing::warn!("重置全文搜索回填标记失败: {err}");
    }
}

pub(super) async fn init_backfill(pool: &SqlitePool) -> Result<Option<BackfillState>, StoreError> {
    if get_meta_lossy(pool, BACKFILL_DONE_KEY).await?.as_deref() == Some("1") {
        return Ok(None);
    }
    let sessions: Vec<(String, String, String)> =
        sqlx::query_as("SELECT id, title, cwd FROM sessions WHERE parent_id IS NULL")
            .fetch_all(pool)
            .await
            .map_err(query_err)?;
    if sessions.is_empty() {
        let has_events: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM events)")
            .fetch_one(pool)
            .await
            .map_err(query_err)?;
        if has_events {
            return Ok(None);
        }
        let mut tx = pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        mark_backfill_done_tx(&mut tx).await?;
        tx.commit().await.map_err(query_err)?;
        return Ok(None);
    }
    let latest_seq: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM events WHERE seq >= 0")
            .fetch_one(pool)
            .await
            .map_err(query_err)?;
    let raw_cursor = get_meta_lossy(pool, BACKFILL_CURSOR_KEY)
        .await?
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let cursor = if raw_cursor < 0 || raw_cursor > latest_seq {
        tracing::warn!(
            raw_cursor,
            latest_seq,
            "检测到损坏的全文搜索回填游标，已重置为 0"
        );
        0
    } else {
        raw_cursor
    };
    upsert_meta_batch(pool, &sessions).await?;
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

pub(super) async fn step_backfill_chunk(
    pool: &SqlitePool,
    state: &mut BackfillState,
    flags: &WorkerFlags,
) -> Result<bool, StoreError> {
    let rows = sqlx::query(
        "SELECT seq, session_id, event_type, \
                CASE WHEN event_type IN ('user_message', 'user_steered', 'text_delta', 'stream_rollback') \
                     THEN payload_json ELSE '' END AS payload \
         FROM events \
         WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2",
    )
    .bind(state.cursor)
    .bind(BACKFILL_CHUNK)
    .fetch_all(pool)
    .await
    .map_err(query_err)?;

    let exhausted = (rows.len() as i64) < BACKFILL_CHUNK;
    let mut last_seq = state.cursor;
    let mut docs: Vec<(String, String, String)> = Vec::new();
    for row in rows {
        let Ok(seq) = row.try_get::<i64, _>("seq") else {
            tracing::warn!("回填全文索引跳过 seq 列损坏的事件行");
            continue;
        };
        last_seq = seq;
        let sid_opt: Option<String> = match row.try_get("session_id") {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(seq, "回填全文索引跳过 session_id 列损坏的事件行: {err}");
                continue;
            }
        };
        let Some(sid) = sid_opt.as_deref().filter(|s| state.top_ids.contains(*s)) else {
            continue;
        };
        let (Ok(kind), Ok(json)) = (
            row.try_get::<String, _>("event_type"),
            row.try_get::<String, _>("payload"),
        ) else {
            tracing::warn!(seq, session_id = sid, "回填全文索引跳过列类型损坏的事件行");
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
        if state.dropped_during_backfill || flags.needs_backfill_reset.swap(false, Ordering::AcqRel)
        {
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
