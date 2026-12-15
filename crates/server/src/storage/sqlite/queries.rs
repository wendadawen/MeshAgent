//! 切换 Agent 档案、统计遥测查询、回合启动合批落盘与启动恢复事务。

use mesh_protocol::{ErrorCode, ErrorPayload, Event, EventEnvelope, Session};
use sqlx::SqlitePool;

use super::codec::{EventRow, codec_err, decode_envelopes, query_err, write_event, write_session};
use super::collab::close_running_turns;
use crate::storage::traits::{AgentProfile, StoreError};

/// 读取会话内部保存的各 Agent 模型参数与原生线程标识。
pub(super) async fn get_agent_profiles(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Vec<AgentProfile>, StoreError> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT agent_profiles_json FROM sessions WHERE id = ?")
            .bind(session_id)
            .fetch_optional(pool)
            .await
            .map_err(query_err)?;
    let Some((profiles_json,)) = row else {
        return Ok(Vec::new());
    };
    Ok(profiles_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(codec_err)?
        .unwrap_or_default())
}

enum SessionTxExtra {
    None,
    AgentProfiles(Option<String>),
    ClearAutoContinuePaused,
}

/// 统一 `BEGIN IMMEDIATE -> write_session -> 可选附加列更新 -> 批量 write_event -> commit` 事务骨架。
async fn write_session_and_events(
    pool: &SqlitePool,
    attachments_dir: Option<&std::path::Path>,
    session: &Session,
    events: Vec<Event>,
    extra: SessionTxExtra,
) -> Result<Vec<EventEnvelope>, StoreError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    write_session(&mut *tx, session).await?;
    match extra {
        SessionTxExtra::None => {}
        SessionTxExtra::AgentProfiles(profiles_json) => {
            sqlx::query("UPDATE sessions SET agent_profiles_json = ? WHERE id = ?")
                .bind(profiles_json)
                .bind(&session.id)
                .execute(&mut *tx)
                .await
                .map_err(query_err)?;
        }
        SessionTxExtra::ClearAutoContinuePaused => {
            sqlx::query(
                "UPDATE sessions SET auto_continue_paused = 0 \
                 WHERE id = ? AND auto_continue_paused != 0",
            )
            .bind(&session.id)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
        }
    }
    let mut envelopes = Vec::with_capacity(events.len());
    for event in events {
        envelopes.push(write_event(&mut *tx, attachments_dir, Some(&session.id), event).await?);
    }
    tx.commit().await.map_err(query_err)?;
    Ok(envelopes)
}

/// 在单个 `BEGIN IMMEDIATE` 事务内原子写入会话快照、各 Agent 线程档案与切换事件。
pub(super) async fn save_session_switch_events(
    pool: &SqlitePool,
    attachments_dir: Option<&std::path::Path>,
    session: &Session,
    profiles: &[AgentProfile],
    events: Vec<Event>,
) -> Result<Vec<EventEnvelope>, StoreError> {
    let profiles_json = (!profiles.is_empty())
        .then(|| serde_json::to_string(profiles))
        .transpose()
        .map_err(codec_err)?;
    write_session_and_events(
        pool,
        attachments_dir,
        session,
        events,
        SessionTxExtra::AgentProfiles(profiles_json),
    )
    .await
}

/// 用 `ORDER BY +seq` 引导 SQLite 走 `idx_events_session_type_seq`，避免切会话时扫整条会话所有事件。
pub(super) async fn list_session_telemetry_events(
    pool: &SqlitePool,
    session_id: &str,
    after_seq: u64,
    through_seq: u64,
) -> Result<Vec<EventEnvelope>, StoreError> {
    let rows: Vec<EventRow> = sqlx::query_as(
        "SELECT seq, ts, session_id, payload_json FROM events \
         WHERE session_id = ?1 \
           AND seq > ?2 AND seq <= ?3 AND event_type IN ('turn_finished', 'context_updated', 'agent_switched') \
         ORDER BY +seq ASC",
    )
    .bind(session_id)
    .bind(super::codec::as_i64(after_seq,"after_seq")?)
    .bind(super::codec::as_i64(through_seq,"through_seq")?)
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
    let extra = if clear_auto_continue_paused {
        SessionTxExtra::ClearAutoContinuePaused
    } else {
        SessionTxExtra::None
    };
    write_session_and_events(pool, attachments_dir, session, events, extra).await
}

/// 启动恢复：在单个 `BEGIN IMMEDIATE` 事务内复位忙碌会话、为每个被复位会话落盘中断收尾事件并闭合运行中协作轮次。
/// 任一步失败整体回滚，保证“状态已复位但缺收尾事件”的中间态不会落盘；重复调用无忙碌会话时为空操作。
pub(super) async fn reset_busy_sessions(
    pool: &SqlitePool,
    attachments_dir: Option<&std::path::Path>,
    now: i64,
) -> Result<Vec<String>, StoreError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    let ids: Vec<String> = sqlx::query_scalar(
        "UPDATE sessions SET status = 'idle', updated_at = ? \
         WHERE status IN ('running', 'waiting_approval') RETURNING id",
    )
    .bind(now)
    .fetch_all(&mut *tx)
    .await
    .map_err(query_err)?;
    // 先写事件再闭合协作轮次，使被中断轮次的 end_seq 覆盖到该收尾事件。
    for id in &ids {
        let event = Event::TurnFinished {
            turn_id: format!("recovered-{now}"),
            ok: false,
            interrupted: true,
            error: Some(ErrorPayload::new(
                ErrorCode::AgentExited,
                "Hub 重启，上轮运行已中断",
            )),
            duration_ms: 0,
            wait_ms: 0,
            model: None,
            provider: None,
            usage: None,
        };
        write_event(&mut *tx, attachments_dir, Some(id), event).await?;
    }
    close_running_turns(&mut tx, None, now).await?;
    tx.commit().await.map_err(query_err)?;
    Ok(ids)
}

pub(super) async fn recent_event_headers(
    pool: &SqlitePool,
    through: u64,
    limit: u32,
) -> Result<Vec<(u64, Option<String>, String)>, StoreError> {
    let rows: Vec<(i64, Option<String>, String)> = sqlx::query_as(
        "SELECT seq, session_id, event_type FROM events WHERE seq <= ? \
         AND event_type NOT IN ('session_cleared','native_agents_updated','child_archive_failed') \
         ORDER BY seq DESC LIMIT ?",
    )
    .bind(super::codec::as_i64(through, "through")?)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(query_err)?;
    rows.into_iter()
        .map(|(seq, sid, kind)| Ok((super::codec::as_u64(seq, "seq")?, sid, kind)))
        .collect()
}
