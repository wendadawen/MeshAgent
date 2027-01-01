//! 全文搜索后台回填状态机、单会话补建、溢出自愈与实时任务执行。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::Ordering;

use mesh_protocol::Event;
use sqlx::{Row, SqlitePool};
use tokio::sync::oneshot;

use super::codec::{as_i64, get_meta_lossy, query_err};
use super::search::{
    BACKFILL_CURSOR_KEY, BACKFILL_DONE_KEY, BoundedText, MAX_INDEX_CHARS, SessionScope,
    clear_backfill_markers_tx, collect_turn_text, delete_session_docs, index_finished_turn_text,
    mark_backfill_done_tx, session_scope, set_meta_tx, upsert_doc_tx,
};
pub(super) use super::search_flags::{
    RescanOutcome, run_inprocess_rescan_outcome, upsert_meta_batch,
};
use super::search_flags::{RescanSnapshot, WorkerFlags};
use super::search_worker::SearchJob;
use crate::storage::StoreError;

const PENDING_SESSIONS_CAP: usize = 512;
const BACKFILL_CHUNK: i64 = 500;
const INDEXABLE_EVENT_TYPES_SQL: &str = "('user_message', 'user_steered', 'turn_started', 'text_delta', 'stream_rollback', 'turn_finished')";

pub(super) struct BackfillState {
    pub(super) top_ids: HashSet<String>,
    pub(super) dirty_after_resume: HashSet<String>,
    pub(super) cursor: i64,
    pub(super) buffers: HashMap<String, BoundedText>,
    pub(super) waiters: Vec<oneshot::Sender<()>>,
    pub(super) dropped_during_backfill: bool,
    pub(super) rescan_snapshot: Option<RescanSnapshot>,
    pub(super) done: bool,
}

impl BackfillState {
    pub(super) fn wake_waiters(&mut self) {
        wake_waiters(&mut self.waiters);
    }
}

pub(super) fn wake_waiters(waiters: &mut Vec<oneshot::Sender<()>>) {
    for waiter in waiters.drain(..) {
        let _ = waiter.send(());
    }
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
    tx.commit().await.map_err(query_err)
}

fn evict_failed_meta(cache: &StdMutex<HashMap<String, String>>, sid: &str, failed_raw: &str) {
    let mut guard = crate::util::lock_unpoisoned(cache);
    if guard.get(sid).is_some_and(|v| v == failed_raw) {
        guard.remove(sid);
    }
}

async fn backfill_single_session_events(pool: &SqlitePool, sid: &str) -> Result<(), StoreError> {
    let (mut cursor, mut buf, mut docs) = (-1i64, BoundedText::default(), Vec::new());
    loop {
        let rows = sqlx::query(&format!(
            "SELECT seq, event_type, payload_json FROM events \
             WHERE session_id = ?1 AND seq > ?2 AND event_type IN {INDEXABLE_EVENT_TYPES_SQL} \
             ORDER BY seq ASC LIMIT ?3"
        ))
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
            let (Ok(k), Ok(json)) = (
                row.try_get::<String, _>("event_type"),
                row.try_get::<String, _>("payload_json"),
            ) else {
                continue;
            };
            match k.as_str() {
                "user_message" | "user_steered" => {
                    if let Ok(Event::UserMessage { text, .. } | Event::UserSteered { text, .. }) =
                        serde_json::from_str(&json)
                        && !text.trim().is_empty()
                    {
                        docs.push((format!("msg:{seq}"), text));
                    }
                }
                "turn_started" => buf = BoundedText::default(),
                "text_delta" => {
                    if let Ok(Event::TextDelta { text }) = serde_json::from_str(&json) {
                        buf.push_capped(&text, MAX_INDEX_CHARS);
                    }
                }
                "stream_rollback" => {
                    if let Ok(Event::StreamRollback { channel, chars }) =
                        serde_json::from_str(&json)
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
    tx.commit().await.map_err(query_err)
}

fn mark_unscoped_event(
    scope: SessionScope,
    pending: &mut HashSet<String>,
    sid: String,
    flags: &WorkerFlags,
) {
    if matches!(scope, SessionScope::Error) {
        flags.mark_events_dirty();
    } else if matches!(scope, SessionScope::Missing) {
        if pending.contains(&sid) || pending.len() < PENDING_SESSIONS_CAP {
            pending.insert(sid);
            flags.mark_reset_needed();
        } else {
            flags.mark_events_dirty();
        }
    }
}

async fn step_until_paused(
    pool: &SqlitePool,
    state: &mut BackfillState,
    flags: &WorkerFlags,
    label: &str,
) -> bool {
    while !flags.stop_backfill.load(Ordering::Acquire)
        && !flags.paused_for_compact.load(Ordering::Acquire)
    {
        match step_backfill_chunk(pool, state, flags).await {
            Ok(false) => tokio::task::yield_now().await,
            Ok(true) => return true,
            Err(err) => {
                tracing::warn!("{label}，保留重试标记: {err}");
                break;
            }
        }
    }
    false
}

pub(super) async fn handle_job(
    pool: &SqlitePool,
    job: SearchJob,
    backfill_state: &mut Option<BackfillState>,
    deferred_waiters: &mut Vec<oneshot::Sender<()>>,
    caches: (
        &StdMutex<HashMap<String, String>>,
        &StdMutex<HashSet<String>>,
    ),
    pending_sessions: &mut HashSet<String>,
    flags: &WorkerFlags,
) {
    let (last_meta, cleared_children) = caches;
    match job {
        SearchJob::Wake => {}
        SearchJob::Meta(sid, raw) => {
            if let Err(err) = upsert_single_doc(pool, &sid, "meta", &raw).await {
                tracing::warn!(session_id = %sid, "异步更新会话搜索元数据失败，已清除缓存并标记回填: {err}");
                evict_failed_meta(last_meta, &sid, &raw);
                flags.mark_meta_dirty();
            } else if pending_sessions.remove(&sid)
                && let Err(err) = backfill_single_session_events(pool, &sid).await
            {
                tracing::warn!(session_id = %sid, "补建先于会话创建的事件索引失败: {err}");
                flags.mark_events_dirty();
            }
        }
        SearchJob::DeleteSession(sid) => {
            pending_sessions.remove(&sid);
            if let Some(state) = backfill_state.as_mut() {
                state.top_ids.remove(&sid);
                state.dirty_after_resume.remove(&sid);
                state.buffers.remove(&sid);
            }
            if let Err(err) = delete_session_docs(pool, &sid).await {
                tracing::warn!(session_id = %sid, "清理转为子会话的残留搜索索引失败: {err}");
                crate::util::lock_unpoisoned(cleared_children).remove(&sid);
                flags.mark_meta_dirty();
            }
        }
        SearchJob::UserMessage(sid, seq, text) => match session_scope(pool, &sid).await {
            SessionScope::TopLevel => {
                if let Err(err) = upsert_single_doc(pool, &sid, &format!("msg:{seq}"), &text).await
                {
                    tracing::warn!(session_id = %sid, seq, "异步索引用户消息失败，已标记回填: {err}");
                    flags.mark_events_dirty();
                }
            }
            other => mark_unscoped_event(other, pending_sessions, sid, flags),
        },
        SearchJob::TurnFinished(sid, end_seq) => match session_scope(pool, &sid).await {
            SessionScope::TopLevel => {
                if let Err(err) = index_finished_turn_text(pool, &sid, end_seq).await {
                    tracing::warn!(session_id = %sid, end_seq, "异步索引回合正文失败，已标记回填: {err}");
                    flags.mark_events_dirty();
                }
            }
            other => mark_unscoped_event(other, pending_sessions, sid, flags),
        },
        SearchJob::Flush(wait_backfill, ack) => {
            let outer_is_rescan = backfill_state
                .as_ref()
                .is_some_and(|s| s.rescan_snapshot.is_some() && !s.done);
            let outer_dirty =
                backfill_state
                    .as_ref()
                    .is_some_and(|outer| match outer.rescan_snapshot {
                        Some(snap) => !flags.rescan_snapshot_matches(snap),
                        None => flags.needs_backfill_reset() || flags.events_dropped(),
                    });
            if outer_dirty
                && flags.events_dropped()
                && let Some(outer) = backfill_state.as_mut()
            {
                outer.dropped_during_backfill = true;
            }
            if outer_is_rescan && !outer_dirty {
                if let Some(outer) = backfill_state.as_mut() {
                    let done =
                        step_until_paused(pool, outer, flags, "推进全文搜索补建分片失败").await;
                    outer.done = done && !flags.has_any_dirty() && !outer.dropped_during_backfill;
                }
            } else {
                maybe_reset_backfill_marker(pool, flags).await;
                if flags.needs_inprocess_rescan()
                    && !flags.stop_backfill.load(Ordering::Acquire)
                    && !flags.paused_for_compact.load(Ordering::Acquire)
                {
                    match run_inprocess_rescan_outcome(pool, flags).await {
                        RescanOutcome::Started(rescan_box) => {
                            let mut rescan_state = *rescan_box;
                            let done = step_until_paused(
                                pool,
                                &mut rescan_state,
                                flags,
                                "进程内补建全文搜索索引分片失败",
                            )
                            .await;
                            if done
                                && !flags.has_any_dirty()
                                && !rescan_state.dropped_during_backfill
                            {
                                // 丢弃旧 outer（避免残留 dropped_during_backfill 引发二次重扫与抹除完成标记），立即唤醒既有 waiters。
                                if let Some(mut outer) = backfill_state.take() {
                                    outer.wake_waiters();
                                }
                            } else {
                                if let Some(prev) = backfill_state.take() {
                                    rescan_state.waiters.extend(prev.waiters);
                                }
                                rescan_state.waiters.append(deferred_waiters);
                                rescan_state.done = false;
                                *backfill_state = Some(rescan_state);
                            }
                        }
                        RescanOutcome::EmptyConverged => {
                            // 无顶层会话已在事务内收敛：彻底丢弃旧 outer，杜绝反转刚刚写入或清除的完成标记。
                            if let Some(mut outer) = backfill_state.take() {
                                outer.wake_waiters();
                            }
                            if !flags.has_any_dirty() {
                                wake_waiters(deferred_waiters);
                            }
                        }
                        RescanOutcome::MetaDoneOrRetry => {
                            if !flags.has_any_dirty()
                                && let Some(outer) = backfill_state.as_mut()
                            {
                                outer.rescan_snapshot = None;
                            }
                        }
                    }
                } else if !flags.has_any_dirty()
                    && let Some(outer) = backfill_state.as_mut()
                {
                    outer.rescan_snapshot = None;
                }
            }
            let still_dirty_rescan =
                flags.needs_inprocess_rescan() && !flags.stop_backfill.load(Ordering::Acquire);
            if wait_backfill
                && let Some(outer) = backfill_state.as_mut()
                && (!outer.done || still_dirty_rescan)
            {
                outer.done = false;
                outer.waiters.push(ack);
            } else if wait_backfill && still_dirty_rescan {
                deferred_waiters.push(ack);
            } else {
                if !flags.has_any_dirty() && backfill_state.as_ref().is_none_or(|s| s.done) {
                    wake_waiters(deferred_waiters);
                }
                let _ = ack.send(());
            }
        }
    }
}

pub(super) async fn maybe_reset_backfill_marker(pool: &SqlitePool, flags: &WorkerFlags) {
    let Some(reset_epoch) = flags.snapshot_reset() else {
        return;
    };
    let res: Result<(), StoreError> = async {
        let mut tx = pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        clear_backfill_markers_tx(&mut tx).await?;
        tx.commit().await.map_err(query_err)
    }
    .await;
    match res {
        Ok(()) => flags.clear_reset_if(reset_epoch),
        Err(err) => tracing::warn!("重置全文搜索回填标记失败，保留重试标记: {err}"),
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
        if !has_events {
            let mut tx = pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(query_err)?;
            mark_backfill_done_tx(&mut tx).await?;
            tx.commit().await.map_err(query_err)?;
        }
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
        .unwrap_or(-1);
    let cursor = if raw_cursor < -1 || raw_cursor > latest_seq {
        tracing::warn!(
            raw_cursor,
            latest_seq,
            "检测到损坏的全文搜索回填游标，已重置为 -1"
        );
        -1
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
        rescan_snapshot: None,
        done: false,
    }))
}

pub(super) async fn step_backfill_chunk(
    pool: &SqlitePool,
    state: &mut BackfillState,
    flags: &WorkerFlags,
) -> Result<bool, StoreError> {
    let rows = sqlx::query(&format!(
        "SELECT seq, session_id, event_type, \
                CASE WHEN event_type IN ('user_message', 'user_steered', 'text_delta', 'stream_rollback') \
                     THEN payload_json ELSE '' END AS payload \
         FROM events \
         WHERE seq > ?1 AND event_type IN {INDEXABLE_EVENT_TYPES_SQL} \
         ORDER BY seq ASC LIMIT ?2"
    ))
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
    let reset_epoch_before_commit = flags.snapshot_reset();
    let wrote_done = if exhausted {
        let can_mark_done = !state.dropped_during_backfill
            && match state.rescan_snapshot {
                Some(snap) => flags.rescan_snapshot_matches(snap),
                None => !flags.has_any_dirty(),
            };
        if can_mark_done {
            mark_backfill_done_tx(&mut tx).await?;
            true
        } else {
            clear_backfill_markers_tx(&mut tx).await?;
            false
        }
    } else {
        let cursor_str = as_i64(last_seq.max(0) as u64, "cursor")?.to_string();
        set_meta_tx(&mut tx, BACKFILL_CURSOR_KEY, &cursor_str).await?;
        false
    };
    tx.commit().await.map_err(query_err)?;
    state.cursor = last_seq;
    if exhausted {
        if wrote_done {
            if let Some(snap) = state.rescan_snapshot {
                flags.clear_after_rescan_done(snap);
            }
        } else if let Some(ep) = match state.rescan_snapshot {
            Some(s) => s.reset_epoch,
            None => reset_epoch_before_commit,
        } {
            flags.clear_reset_if(ep);
        }
    }
    Ok(exhausted)
}
