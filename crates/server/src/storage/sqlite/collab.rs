//! 协作轮次持久化、处理回执、范围事件分页、父子查询与自动继续暂停标记。

use std::collections::HashSet;

use mesh_protocol::{CollabTurn, CollabTurnStatus, EventEnvelope, Session};
use sqlx::{FromRow, Sqlite, SqlitePool, Transaction};

use super::codec::{
    EventRow, SESSION_COLS, SessionRow, as_i64, decode_envelopes, enum_token, opt_i64, opt_u64,
    parse_enum, query_err,
};
use crate::storage::traits::StoreError;

const COLLAB_TURN_COLS: &str = "turn_id, parent_id, child_id, round, status, start_seq, end_seq, \
    error, handled_at, created_at, finished_at";

#[derive(Debug, FromRow)]
struct CollabTurnRow {
    turn_id: String,
    parent_id: String,
    child_id: String,
    round: i64,
    status: String,
    start_seq: Option<i64>,
    end_seq: Option<i64>,
    error: Option<String>,
    handled_at: Option<i64>,
    created_at: i64,
    finished_at: Option<i64>,
}

impl CollabTurnRow {
    fn into_turn(self) -> Result<CollabTurn, StoreError> {
        let round =
            u32::try_from(self.round).map_err(|_| StoreError::Codec("round数值无效".into()))?;
        Ok(CollabTurn {
            turn_id: self.turn_id,
            parent_id: self.parent_id,
            child_id: self.child_id,
            round,
            status: parse_enum(&self.status)?,
            start_seq: opt_u64(self.start_seq, "start_seq")?,
            end_seq: opt_u64(self.end_seq, "end_seq")?,
            summary: None,
            error: self.error,
            handled_at: self.handled_at,
            created_at: self.created_at,
            finished_at: self.finished_at,
        })
    }
}

fn validate_turn_input(turn: &CollabTurn) -> Result<(), StoreError> {
    if turn.turn_id.trim().is_empty()
        || turn.parent_id.trim().is_empty()
        || turn.child_id.trim().is_empty()
    {
        return Err(StoreError::Codec(
            "协作轮次的 turn_id/parent_id/child_id 不能为空".into(),
        ));
    }
    if let (Some(start), Some(end)) = (turn.start_seq, turn.end_seq)
        && end < start
    {
        return Err(StoreError::Codec("end_seq 不能小于 start_seq".into()));
    }
    Ok(())
}

fn check_terminal_replay(existing: &CollabTurn, incoming: &CollabTurn) -> Result<(), StoreError> {
    if incoming.status != existing.status {
        return Err(StoreError::Conflict(
            "终态协作轮次不可回退或变更状态".into(),
        ));
    }
    if incoming.start_seq.is_some() && incoming.start_seq != existing.start_seq {
        return Err(StoreError::Conflict(
            "终态协作轮次不可修改 start_seq".into(),
        ));
    }
    if incoming.end_seq.is_some() && incoming.end_seq != existing.end_seq {
        return Err(StoreError::Conflict("终态协作轮次不可修改 end_seq".into()));
    }
    if incoming.error != existing.error {
        return Err(StoreError::Conflict("终态协作轮次不可修改 error".into()));
    }
    Ok(())
}

pub(super) async fn list_child_sessions(
    pool: &SqlitePool,
    parent_id: &str,
    include_archived: bool,
) -> Result<Vec<Session>, StoreError> {
    let archived_filter = if include_archived {
        ""
    } else {
        " AND archived = 0"
    };
    let sql = format!(
        "SELECT {SESSION_COLS} FROM sessions WHERE parent_id = ?{archived_filter} \
         ORDER BY created_at ASC, id ASC"
    );
    let rows: Vec<SessionRow> = sqlx::query_as(&sql)
        .bind(parent_id)
        .fetch_all(pool)
        .await
        .map_err(query_err)?;
    rows.into_iter().map(SessionRow::into_session).collect()
}

pub(super) async fn is_auto_continue_paused(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<bool, StoreError> {
    let paused: Option<i64> =
        sqlx::query_scalar("SELECT auto_continue_paused FROM sessions WHERE id = ?")
            .bind(session_id)
            .fetch_optional(pool)
            .await
            .map_err(query_err)?;
    Ok(paused.is_some_and(|flag| flag != 0))
}

pub(super) async fn set_auto_continue_paused(
    pool: &SqlitePool,
    session_id: &str,
    paused: bool,
) -> Result<bool, StoreError> {
    let value: i64 = if paused { 1 } else { 0 };
    let res = sqlx::query("UPDATE sessions SET auto_continue_paused = ? WHERE id = ?")
        .bind(value)
        .bind(session_id)
        .execute(pool)
        .await
        .map_err(query_err)?;
    Ok(res.rows_affected() > 0)
}

pub(super) async fn try_pause_auto_continue(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<bool, StoreError> {
    let res = sqlx::query(
        "UPDATE sessions SET auto_continue_paused = 1 \
         WHERE id = ? AND auto_continue_paused = 0",
    )
    .bind(session_id)
    .execute(pool)
    .await
    .map_err(query_err)?;
    Ok(res.rows_affected() > 0)
}

pub(super) async fn upsert_turn(
    pool: &SqlitePool,
    turn: &CollabTurn,
) -> Result<CollabTurn, StoreError> {
    validate_turn_input(turn)?;
    let status_token = enum_token(&turn.status)?;
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    let select_sql = format!("SELECT {COLLAB_TURN_COLS} FROM collab_turns WHERE turn_id = ?");
    let existing: Option<CollabTurnRow> = sqlx::query_as(&select_sql)
        .bind(&turn.turn_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(query_err)?;

    let saved = match existing {
        None => {
            let ownership: Option<(Option<String>, i64, Option<String>, i64)> = sqlx::query_as(
                "SELECT p.parent_id, p.archived, c.parent_id, c.archived \
                 FROM sessions p JOIN sessions c ON c.id = ?2 WHERE p.id = ?1",
            )
            .bind(&turn.parent_id)
            .bind(&turn.child_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(query_err)?;
            let Some((p_parent, p_archived, c_parent, c_archived)) = ownership else {
                return Err(StoreError::Conflict("协作轮次的父或子会话不存在".into()));
            };
            if p_parent.is_some() || p_archived != 0 {
                return Err(StoreError::Conflict(
                    "协作轮次的父会话必须为未归档顶层会话".into(),
                ));
            }
            if c_parent.as_deref() != Some(turn.parent_id.as_str()) || c_archived != 0 {
                return Err(StoreError::Conflict(
                    "协作轮次的子会话不属于该父会话或已归档".into(),
                ));
            }
            sqlx::query(
                "INSERT INTO collab_turns (
                    turn_id, parent_id, child_id, round, status, start_seq, end_seq,
                    error, handled_at, created_at, finished_at
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&turn.turn_id)
            .bind(&turn.parent_id)
            .bind(&turn.child_id)
            .bind(i64::from(turn.round))
            .bind(&status_token)
            .bind(opt_i64(turn.start_seq, "start_seq")?)
            .bind(opt_i64(turn.end_seq, "end_seq")?)
            .bind(&turn.error)
            .bind(turn.handled_at)
            .bind(turn.created_at)
            .bind(turn.finished_at)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
            CollabTurn {
                summary: None,
                ..turn.clone()
            }
        }
        Some(row) => {
            let existing = row.into_turn()?;
            if existing.parent_id != turn.parent_id
                || existing.child_id != turn.child_id
                || existing.round != turn.round
            {
                return Err(StoreError::Conflict(
                    "协作轮次的父子归属或轮号与既有记录冲突".into(),
                ));
            }
            if existing.status != CollabTurnStatus::Running {
                check_terminal_replay(&existing, turn)?;
                tx.commit().await.map_err(query_err)?;
                return Ok(existing);
            }
            if let (Some(prev), Some(next)) = (existing.start_seq, turn.start_seq)
                && prev != next
            {
                return Err(StoreError::Conflict(
                    "进行中协作轮次不可篡改既有 start_seq".into(),
                ));
            }
            if let (Some(prev), Some(next)) = (existing.end_seq, turn.end_seq)
                && prev != next
            {
                return Err(StoreError::Conflict(
                    "进行中协作轮次不可篡改既有 end_seq".into(),
                ));
            }
            let start_seq = existing.start_seq.or(turn.start_seq);
            let end_seq = existing.end_seq.or(turn.end_seq);
            if let (Some(start), Some(end)) = (start_seq, end_seq)
                && end < start
            {
                return Err(StoreError::Codec("end_seq 不能小于 start_seq".into()));
            }
            let handled_at = existing.handled_at.or(turn.handled_at);
            let finished_at = if turn.status == CollabTurnStatus::Running {
                existing.finished_at
            } else {
                existing.finished_at.or(turn.finished_at)
            };
            sqlx::query(
                "UPDATE collab_turns
                 SET status = ?, start_seq = ?, end_seq = ?, error = ?, handled_at = ?, finished_at = ?
                 WHERE turn_id = ?",
            )
            .bind(&status_token)
            .bind(opt_i64(start_seq, "start_seq")?)
            .bind(opt_i64(end_seq, "end_seq")?)
            .bind(&turn.error)
            .bind(handled_at)
            .bind(finished_at)
            .bind(&turn.turn_id)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
            CollabTurn {
                turn_id: existing.turn_id,
                parent_id: existing.parent_id,
                child_id: existing.child_id,
                round: existing.round,
                status: turn.status,
                start_seq,
                end_seq,
                summary: None,
                error: turn.error.clone(),
                handled_at,
                created_at: existing.created_at,
                finished_at,
            }
        }
    };
    tx.commit().await.map_err(query_err)?;
    Ok(saved)
}

pub(super) async fn get_turn(
    pool: &SqlitePool,
    parent_id: &str,
    child_id: &str,
    turn_id: Option<&str>,
) -> Result<Option<CollabTurn>, StoreError> {
    let row: Option<CollabTurnRow> = match turn_id {
        Some(tid) => {
            let sql = format!(
                "SELECT {COLLAB_TURN_COLS} FROM collab_turns \
                 WHERE turn_id = ? AND parent_id = ? AND child_id = ?"
            );
            sqlx::query_as(&sql)
                .bind(tid)
                .bind(parent_id)
                .bind(child_id)
                .fetch_optional(pool)
                .await
                .map_err(query_err)?
        }
        None => {
            let sql = format!(
                "SELECT {COLLAB_TURN_COLS} FROM collab_turns \
                 WHERE parent_id = ? AND child_id = ? \
                 ORDER BY created_at DESC, round DESC, turn_id DESC LIMIT 1"
            );
            sqlx::query_as(&sql)
                .bind(parent_id)
                .bind(child_id)
                .fetch_optional(pool)
                .await
                .map_err(query_err)?
        }
    };
    row.map(CollabTurnRow::into_turn).transpose()
}

pub(super) async fn next_round(
    pool: &SqlitePool,
    parent_id: &str,
    child_id: &str,
    turn_id: &str,
) -> Result<Option<u32>, StoreError> {
    let (max_round, exists): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(MAX(round), 0), \
                EXISTS(SELECT 1 FROM collab_turns WHERE turn_id = ?3) \
         FROM collab_turns WHERE parent_id = ?1 AND child_id = ?2",
    )
    .bind(parent_id)
    .bind(child_id)
    .bind(turn_id)
    .fetch_one(pool)
    .await
    .map_err(query_err)?;
    if exists != 0 {
        return Ok(None);
    }
    let round = u32::try_from(max_round)
        .map_err(|_| StoreError::Codec("round数值无效".into()))?
        .saturating_add(1);
    Ok(Some(round))
}

pub(super) async fn list_turns(
    pool: &SqlitePool,
    parent_id: &str,
    child_id: Option<&str>,
    unhandled_only: bool,
) -> Result<Vec<CollabTurn>, StoreError> {
    let unhandled_sql = if unhandled_only {
        " AND handled_at IS NULL"
    } else {
        ""
    };
    let rows: Vec<CollabTurnRow> = match child_id {
        Some(child) => {
            let sql = format!(
                "SELECT {COLLAB_TURN_COLS} FROM collab_turns \
                 WHERE parent_id = ? AND child_id = ?{unhandled_sql} \
                 ORDER BY created_at ASC, round ASC, turn_id ASC"
            );
            sqlx::query_as(&sql)
                .bind(parent_id)
                .bind(child)
                .fetch_all(pool)
                .await
                .map_err(query_err)?
        }
        None => {
            let sql = format!(
                "SELECT {COLLAB_TURN_COLS} FROM collab_turns \
                 WHERE parent_id = ?{unhandled_sql} \
                 ORDER BY created_at ASC, round ASC, turn_id ASC"
            );
            sqlx::query_as(&sql)
                .bind(parent_id)
                .fetch_all(pool)
                .await
                .map_err(query_err)?
        }
    };
    rows.into_iter().map(CollabTurnRow::into_turn).collect()
}

pub(super) async fn mark_turns_handled(
    pool: &SqlitePool,
    parent_id: &str,
    turn_ids: &[String],
    now: i64,
) -> Result<Vec<CollabTurn>, StoreError> {
    if turn_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut seen = HashSet::with_capacity(turn_ids.len());
    let sql = format!(
        "UPDATE collab_turns SET handled_at = ?1 \
         WHERE turn_id = ?2 AND parent_id = ?3 AND handled_at IS NULL AND status <> 'running' \
         RETURNING {COLLAB_TURN_COLS}"
    );
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    let mut updated = Vec::new();
    for turn_id in turn_ids {
        if turn_id.trim().is_empty() || !seen.insert(turn_id.as_str()) {
            continue;
        }
        let row: Option<CollabTurnRow> = sqlx::query_as(&sql)
            .bind(now)
            .bind(turn_id)
            .bind(parent_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(query_err)?;
        if let Some(row) = row {
            updated.push(row.into_turn()?);
        }
    }
    tx.commit().await.map_err(query_err)?;
    Ok(updated)
}

/// 启动恢复：仅将遗留 `Running` 轮次闭合为 `Interrupted`，不触碰既有终态与 `handled_at`。
pub(super) async fn close_running_turns_on_restart(
    tx: &mut Transaction<'_, Sqlite>,
    now: i64,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE collab_turns
         SET status = 'interrupted',
             end_seq = COALESCE(
                 end_seq,
                 CASE
                     WHEN start_seq IS NULL THEN 0
                     ELSE MAX(
                         start_seq,
                         COALESCE(
                             (SELECT MAX(e.seq) FROM events e WHERE e.session_id = collab_turns.child_id),
                             0
                         )
                     )
                 END
             ),
             finished_at = COALESCE(finished_at, ?1)
         WHERE status = 'running'",
    )
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(query_err)?;
    Ok(())
}

/// 归档顶层父会话：单事务闭合其全部遗留 `Running` 轮次并标记该父会话全部未处理轮次为已处理。
pub(super) async fn close_and_handle_parent_turns(
    pool: &SqlitePool,
    parent_id: &str,
    now: i64,
) -> Result<(), StoreError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    sqlx::query(
        "UPDATE collab_turns
         SET status = 'interrupted',
             end_seq = COALESCE(
                 end_seq,
                 MAX(
                     COALESCE(start_seq, 0),
                     COALESCE(
                         (SELECT MAX(e.seq) FROM events e WHERE e.session_id = collab_turns.child_id),
                         0
                     )
                 )
             ),
             handled_at = COALESCE(handled_at, ?1),
             finished_at = COALESCE(finished_at, ?1)
         WHERE parent_id = ?2 AND status = 'running'",
    )
    .bind(now)
    .bind(parent_id)
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;
    sqlx::query(
        "UPDATE collab_turns
         SET handled_at = ?1
         WHERE parent_id = ?2 AND handled_at IS NULL",
    )
    .bind(now)
    .bind(parent_id)
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;
    tx.commit().await.map_err(query_err)?;
    Ok(())
}

pub(super) async fn list_events_range(
    pool: &SqlitePool,
    attachments_dir: Option<&std::path::Path>,
    session_id: &str,
    start_seq: Option<u64>,
    end_seq: Option<u64>,
    limit: u32,
) -> Result<Vec<EventEnvelope>, StoreError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    if let (Some(start), Some(end)) = (start_seq, end_seq)
        && start > end
    {
        return Ok(Vec::new());
    }
    let start = as_i64(start_seq.unwrap_or(0), "start_seq")?;
    let end = match end_seq {
        Some(value) => as_i64(value, "end_seq")?,
        None => i64::MAX,
    };
    let rows: Vec<EventRow> = sqlx::query_as(
        "SELECT seq, ts, session_id, payload_json FROM events \
         WHERE session_id = ? AND seq >= ? AND seq <= ? \
         ORDER BY seq ASC LIMIT ?",
    )
    .bind(session_id)
    .bind(start)
    .bind(end)
    .bind(i64::from(limit))
    .fetch_all(pool)
    .await
    .map_err(query_err)?;
    decode_envelopes(rows, attachments_dir)
}
