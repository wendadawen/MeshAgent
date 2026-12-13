//! 切换 Agent、交接检查点与回合启动专用的索引单行查询及合批落盘事务。

use mesh_protocol::{Event, EventEnvelope, Session};
use sqlx::{Executor, Sqlite, SqlitePool};

use super::codec::{
    EventRow, as_i64, as_u64, codec_err, decode_envelopes, opt_i64, opt_u64, query_err,
    write_event, write_session,
};
use crate::storage::traits::{AgentCheckpoint, SessionHandoff, StoreError};

/// 读取会话内部保存的跨 Agent 检查点与待交接起始序号。
pub(super) async fn get_session_handoff(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<SessionHandoff, StoreError> {
    let row: Option<(Option<String>, Option<i64>)> =
        sqlx::query_as("SELECT agent_profiles_json, handoff_after_seq FROM sessions WHERE id = ?")
            .bind(session_id)
            .fetch_optional(pool)
            .await
            .map_err(query_err)?;
    let Some((profiles_json, after_seq)) = row else {
        return Ok(SessionHandoff::default());
    };
    let profiles: Vec<AgentCheckpoint> = profiles_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(codec_err)?
        .unwrap_or_default();
    Ok(SessionHandoff {
        profiles,
        handoff_after_seq: opt_u64(after_seq, "handoff_after_seq")?,
    })
}

/// 单独更新会话待交接起始序号（不影响已保存的各 Agent 检查点）。
pub(super) async fn set_handoff_after_seq(
    pool: &SqlitePool,
    session_id: &str,
    after_seq: Option<u64>,
) -> Result<(), StoreError> {
    sqlx::query("UPDATE sessions SET handoff_after_seq = ? WHERE id = ?")
        .bind(opt_i64(after_seq, "handoff_after_seq")?)
        .bind(session_id)
        .execute(pool)
        .await
        .map_err(query_err)?;
    Ok(())
}

async fn write_handoff<'a>(
    db: impl Executor<'a, Database = Sqlite>,
    session_id: &'a str,
    handoff: &'a SessionHandoff,
) -> Result<(), StoreError> {
    let profiles_json = (!handoff.profiles.is_empty())
        .then(|| serde_json::to_string(&handoff.profiles))
        .transpose()
        .map_err(codec_err)?;
    sqlx::query("UPDATE sessions SET agent_profiles_json = ?, handoff_after_seq = ? WHERE id = ?")
        .bind(profiles_json)
        .bind(opt_i64(handoff.handoff_after_seq, "handoff_after_seq")?)
        .bind(session_id)
        .execute(db)
        .await
        .map_err(query_err)?;
    Ok(())
}

/// 在单个 `BEGIN IMMEDIATE` 事务内原子写入会话快照、交接检查点状态与切换事件。
pub(super) async fn save_session_handoff_events(
    pool: &SqlitePool,
    attachments_dir: Option<&std::path::Path>,
    session: &Session,
    handoff: &SessionHandoff,
    events: Vec<Event>,
) -> Result<Vec<EventEnvelope>, StoreError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    write_session(&mut *tx, session).await?;
    write_handoff(&mut *tx, &session.id, handoff).await?;
    let mut envelopes = Vec::with_capacity(events.len());
    for event in events {
        envelopes.push(write_event(&mut *tx, attachments_dir, Some(&session.id), event).await?);
    }
    tx.commit().await.map_err(query_err)?;
    Ok(envelopes)
}

/// 用历史边界收敛区间并用 `ORDER BY +seq` 引导 SQLite 走 `idx_events_session_type_seq`，避免切会话时扫整条会话所有事件。
pub(super) async fn list_session_telemetry_events(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Vec<EventEnvelope>, StoreError> {
    let rows: Vec<EventRow> = sqlx::query_as(
        "SELECT seq, ts, session_id, payload_json FROM events \
         WHERE session_id = ?1 \
           AND event_type IN ('turn_finished', 'context_updated', 'agent_switched') \
           AND seq > COALESCE((SELECT MAX(seq) FROM events WHERE session_id = ?1 AND event_type = 'session_cleared'), 0) \
         ORDER BY +seq ASC",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await
    .map_err(query_err)?;
    decode_envelopes(rows, None)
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

/// 走 `idx_events_session_type_seq` 查出最近一次切换边界之后的最新成功回合结束序号。
pub(super) async fn latest_checkpoint_seq(
    pool: &SqlitePool,
    session_id: &str,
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
          AND json_extract(payload_json, '$.ok') = 1
        ORDER BY seq DESC
        LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await
    .map_err(query_err)?;
    row.map(|(seq,)| as_u64(seq, "seq")).transpose()
}

/// 走 `idx_events_session_type_seq` 覆盖索引判断 `max(after_seq, 历史清屏序号)` 之后是否存在可交接事件。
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
