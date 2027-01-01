//! 协作轮次随会话事件在同一事务内写入。
use super::super::codec::{
    COLLAB_TURN_COLS, CollabTurnRow, collab_status_as_str, is_unique_violation, opt_i64, query_err,
};
use super::{SqliteStore, check_terminal_replay, validate_turn_input, verify_collab_ownership};
use crate::storage::StoreError;
use mesh_protocol::{CollabTurn, CollabTurnStatus};
use sqlx::{Sqlite, Transaction};

impl SqliteStore {
    pub(in crate::storage::sqlite) async fn upsert_turn_tx(
        tx: &mut Transaction<'_, Sqlite>,
        turn: &CollabTurn,
    ) -> Result<CollabTurn, StoreError> {
        validate_turn_input(turn)?;
        let status_token = collab_status_as_str(turn.status);
        let select_sql = format!("SELECT {COLLAB_TURN_COLS} FROM collab_turns WHERE turn_id = ?");
        let existing: Option<CollabTurnRow> = sqlx::query_as(&select_sql)
            .bind(&turn.turn_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(query_err)?;

        let saved = match existing {
            None => {
                verify_collab_ownership(tx, &turn.parent_id, &turn.child_id, false).await?;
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
                .bind(status_token)
                .bind(opt_i64(turn.start_seq, "start_seq")?)
                .bind(opt_i64(turn.end_seq, "end_seq")?)
                .bind(&turn.error)
                .bind(turn.handled_at)
                .bind(turn.created_at)
                .bind(turn.finished_at)
                .execute(&mut **tx)
                .await
                .map_err(|err| {
                    if is_unique_violation(&err) {
                        StoreError::Conflict("协作轮次轮号冲突（同父子对已存在相同轮号）".into())
                    } else {
                        query_err(err)
                    }
                })?;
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
                    let handled_at = existing.handled_at.or(turn.handled_at);
                    let finished_at = existing.finished_at.or(turn.finished_at);
                    if handled_at != existing.handled_at || finished_at != existing.finished_at {
                        sqlx::query(
                            "UPDATE collab_turns SET handled_at = ?, finished_at = ? WHERE turn_id = ?",
                        )
                        .bind(handled_at)
                        .bind(finished_at)
                        .bind(&existing.turn_id)
                        .execute(&mut **tx)
                        .await
                        .map_err(query_err)?;
                    }

                    return Ok(CollabTurn {
                        handled_at,
                        finished_at,
                        ..existing
                    });
                }
                // 更新既有 Running 轮次时复核父子归属（防止换父后错写），
                // 受精确 turn_id 约束时允许在归档竞态下正常落终态（Interrupted/Done/Error）。
                let allow_archived = matches!(
                    turn.status,
                    CollabTurnStatus::Interrupted
                        | CollabTurnStatus::Done
                        | CollabTurnStatus::Error
                );
                verify_collab_ownership(tx, &turn.parent_id, &turn.child_id, allow_archived)
                    .await?;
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
                let error = if turn.status == CollabTurnStatus::Done {
                    None
                } else {
                    turn.error.clone().or(existing.error)
                };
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
                .bind(status_token)
                .bind(opt_i64(start_seq, "start_seq")?)
                .bind(opt_i64(end_seq, "end_seq")?)
                .bind(&error)
                .bind(handled_at)
                .bind(finished_at)
                .bind(&turn.turn_id)
                .execute(&mut **tx)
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
                    error,
                    handled_at,
                    created_at: existing.created_at,
                    finished_at,
                }
            }
        };
        Ok(saved)
    }
}
