//! 切换 Agent 与回合启动专用的索引单行查询及合批落盘事务。

use mesh_protocol::{Event, EventEnvelope, Session};
use sqlx::SqlitePool;

use super::codec::{EventRow, as_i64, as_u64, query_err, write_event, write_session};
use crate::storage::traits::StoreError;

/// 用最近一次清屏序号收敛区间并用 `ORDER BY +seq` 引导 SQLite 走 `idx_events_session_type_seq`，避免切会话时扫整条会话所有事件。
pub(super) async fn list_session_telemetry_events(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Vec<EventEnvelope>, StoreError> {
    let rows: Vec<EventRow> = sqlx::query_as(
        "SELECT seq, ts, session_id, payload_json FROM events \
         WHERE session_id = ?1 \
           AND event_type IN ('turn_finished', 'context_updated', 'session_cleared', 'agent_switched') \
           AND seq >= COALESCE((SELECT MAX(seq) FROM events WHERE session_id = ?1 AND event_type = 'session_cleared'), 0) \
         ORDER BY +seq ASC",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await
    .map_err(query_err)?;
    rows.into_iter()
        .map(|row| row.into_envelope(None))
        .collect()
}

/// 在单个 `BEGIN IMMEDIATE` 事务内原子写入会话快照、可选解除自动继续暂停标记并追加多条会话事件。
pub(super) async fn save_session_events_and_resume(
    pool: &SqlitePool,
    attachments_dir: Option<&std::path::Path>,
    session: &Session,
    events: Vec<Event>,
    clear_auto_continue_paused: bool,
) -> Result<Vec<EventEnvelope>, StoreError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    write_session(&mut *tx, session).await?;
    if clear_auto_continue_paused {
        sqlx::query(
            "UPDATE sessions SET auto_continue_paused = 0 \
             WHERE id = ? AND auto_continue_paused != 0",
        )
        .bind(&session.id)
        .execute(&mut *tx)
        .await
        .map_err(query_err)?;
    }
    let mut envelopes = Vec::with_capacity(events.len());
    for event in events {
        envelopes.push(write_event(&mut *tx, attachments_dir, Some(&session.id), event).await?);
    }
    tx.commit().await.map_err(query_err)?;
    Ok(envelopes)
}

/// 走 `idx_events_session_type_seq` 查出最近一次清屏/切换边界之后、匹配当前线程的最新回合结束序号。
pub(super) async fn latest_checkpoint_seq(
    pool: &SqlitePool,
    session_id: &str,
    external_id: &str,
) -> Result<Option<u64>, StoreError> {
    let row: Option<(i64,)> = sqlx::query_as(
        "WITH base AS (
            SELECT MAX(
                COALESCE((SELECT MAX(seq) FROM events WHERE session_id = ?1 AND event_type = 'session_cleared'), 0),
                COALESCE((SELECT MAX(seq) FROM events WHERE session_id = ?1 AND event_type = 'agent_switched'), 0)
            ) AS seq
        ),
        boundary AS (
            SELECT COALESCE(
                (
                    SELECT seq FROM events
                    WHERE session_id = ?1
                      AND event_type = 'context_updated'
                      AND seq > (SELECT seq FROM base)
                      AND json_extract(payload_json, '$.reset') = 'switch'
                    ORDER BY seq DESC
                    LIMIT 1
                ),
                (SELECT seq FROM base)
            ) AS seq
        )
        SELECT seq FROM events
        WHERE session_id = ?1
          AND event_type = 'turn_finished'
          AND seq > (SELECT seq FROM boundary)
          AND (
              json_extract(payload_json, '$.ok') = 1
              OR json_extract(payload_json, '$.external_id') = ?2
          )
        ORDER BY seq DESC
        LIMIT 1",
    )
    .bind(session_id)
    .bind(external_id)
    .fetch_optional(pool)
    .await
    .map_err(query_err)?;
    row.map(|(seq,)| as_u64(seq, "seq")).transpose()
}

/// 走 `idx_events_session_type_seq` 覆盖索引判断 `max(after_seq, 最近清屏序号)` 之后是否存在可交接事件。
pub(super) async fn has_handoff_events_after(
    pool: &SqlitePool,
    session_id: &str,
    after_seq: u64,
) -> Result<bool, StoreError> {
    let after = as_i64(after_seq, "after_seq")?;
    let row: (i64,) = sqlx::query_as(
        "WITH bound AS (
            SELECT MAX(
                ?2,
                COALESCE((SELECT MAX(seq) FROM events WHERE session_id = ?1 AND event_type = 'session_cleared'), 0)
            ) AS seq
        )
        SELECT EXISTS (
            SELECT 1 FROM events
            WHERE session_id = ?1
              AND event_type IN (
                  'user_message',
                  'user_steered',
                  'text_delta',
                  'tool_started',
                  'tool_finished',
                  'approval_resolved',
                  'question_requested',
                  'question_resolved'
              )
              AND seq > (SELECT seq FROM bound)
        )",
    )
    .bind(session_id)
    .bind(after)
    .fetch_one(pool)
    .await
    .map_err(query_err)?;
    Ok(row.0 != 0)
}
