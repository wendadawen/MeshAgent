//! 协作生命周期事务：启动恢复闭合、原子脱离截断与旧版协作快照迁移。

use mesh_protocol::{CollabTurnStatus, Session, SessionStatus};
use sqlx::{Sqlite, SqlitePool, Transaction};

use super::codec::{SESSION_COLS, SessionRow, as_i64, enum_token, query_err};
use crate::storage::traits::StoreError;

const LEGACY_ARCHIVED_MIGRATION_KEY: &str = "collab_legacy_archived_migrated";

fn legacy_snapshot_status(status: SessionStatus) -> CollabTurnStatus {
    match status {
        SessionStatus::Idle => CollabTurnStatus::Done,
        SessionStatus::Error => CollabTurnStatus::Error,
        SessionStatus::Running | SessionStatus::WaitingApproval => CollabTurnStatus::Interrupted,
    }
}

/// 一次性幂等迁移旧库中无轮次的直属旧协作（已归档或有历史内容的未归档子会话），
/// 补记一条已处理的历史只读快照，不重复存原文也不扫描全表事件。
pub(super) async fn migrate_legacy_archived(pool: &SqlitePool) -> Result<(), StoreError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    let done: Option<(String,)> = sqlx::query_as("SELECT value FROM meta WHERE key = ?")
        .bind(LEGACY_ARCHIVED_MIGRATION_KEY)
        .fetch_optional(&mut *tx)
        .await
        .map_err(query_err)?;
    if done.is_some() {
        tx.commit().await.map_err(query_err)?;
        return Ok(());
    }
    sqlx::query(
        "INSERT OR IGNORE INTO collab_turns (
            turn_id, parent_id, child_id, round, status, start_seq, end_seq,
            error, handled_at, created_at, finished_at
         )
         SELECT
            CASE
                WHEN s.archived = 1 THEN 'legacy-archived:' || s.id
                ELSE 'legacy-snapshot:' || s.id
            END,
            s.parent_id,
            s.id,
            1,
            CASE
                WHEN s.status = 'error' THEN 'error'
                WHEN s.status IN ('running', 'waiting_approval', 'waiting_question', 'queued') THEN 'interrupted'
                ELSE 'done'
            END,
            NULL,
            COALESCE((SELECT MAX(e.seq) FROM events e WHERE e.session_id = s.id), 0),
            NULL,
            s.updated_at,
            s.created_at,
            s.updated_at
         FROM sessions s
         JOIN sessions p ON p.id = s.parent_id
         WHERE s.parent_id IS NOT NULL
           AND TRIM(s.parent_id) <> ''
           AND (p.parent_id IS NULL OR TRIM(p.parent_id) = '')
           AND (
               s.archived = 1
               OR EXISTS (
                   SELECT 1 FROM events e
                   WHERE e.session_id = s.id
                     AND e.event_type NOT IN (
                         'session_updated',
                         'queue_updated',
                         'hub_invalidated',
                         'collab_turn_updated',
                         'child_archive_failed'
                     )
               )
           )
           AND NOT EXISTS (
               SELECT 1 FROM collab_turns ct
               WHERE ct.parent_id = s.parent_id AND ct.child_id = s.id
           )",
    )
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;
    sqlx::query(
        "INSERT INTO meta (key, value) VALUES (?, '1') \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(LEGACY_ARCHIVED_MIGRATION_KEY)
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;
    tx.commit().await.map_err(query_err)?;
    Ok(())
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
                     WHEN start_seq IS NOT NULL
                          AND COALESCE((SELECT MAX(e.seq) FROM events e WHERE e.session_id = collab_turns.child_id), 0) < start_seq
                         THEN start_seq
                     ELSE (SELECT MAX(e.seq) FROM events e WHERE e.session_id = collab_turns.child_id)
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

/// 原子脱离未归档子会话并截断旧可读范围。
pub(super) async fn detach_child(
    pool: &SqlitePool,
    parent_id: &str,
    child_id: &str,
    cutoff_seq: u64,
    now: i64,
) -> Result<Session, StoreError> {
    let cutoff = as_i64(cutoff_seq, "cutoff_seq")?;
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    let session_sql = format!("SELECT {SESSION_COLS} FROM sessions WHERE id = ?");
    let row: Option<SessionRow> = sqlx::query_as(&session_sql)
        .bind(child_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(query_err)?;
    let mut session = row
        .ok_or_else(|| StoreError::NotFound(child_id.to_owned()))?
        .into_session()?;
    if session.parent_id.as_deref() != Some(parent_id) {
        return Err(StoreError::Conflict(
            "子会话不属于指定父会话或已脱离".into(),
        ));
    }
    if session.archived {
        return Err(StoreError::Conflict("已归档子会话不能单独继续".into()));
    }

    let max_open_start: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(start_seq) FROM collab_turns \
         WHERE parent_id = ?1 AND child_id = ?2 \
           AND (status = 'running' OR end_seq IS NULL) AND start_seq IS NOT NULL",
    )
    .bind(parent_id)
    .bind(child_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(query_err)?;
    if let Some(start) = max_open_start
        && start > cutoff
    {
        return Err(StoreError::Codec(
            "cutoff_seq 不能小于未闭合轮次的 start_seq".into(),
        ));
    }

    sqlx::query(
        "UPDATE collab_turns
         SET status = 'interrupted',
             end_seq = ?1,
             finished_at = COALESCE(finished_at, ?2)
         WHERE parent_id = ?3 AND child_id = ?4 AND status = 'running'",
    )
    .bind(cutoff)
    .bind(now)
    .bind(parent_id)
    .bind(child_id)
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;

    sqlx::query(
        "UPDATE collab_turns SET end_seq = ?1 \
         WHERE parent_id = ?2 AND child_id = ?3 AND end_seq IS NULL",
    )
    .bind(cutoff)
    .bind(parent_id)
    .bind(child_id)
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;

    sqlx::query(
        "UPDATE collab_turns SET handled_at = ?1 \
         WHERE parent_id = ?2 AND child_id = ?3 AND handled_at IS NULL",
    )
    .bind(now)
    .bind(parent_id)
    .bind(child_id)
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;

    let has_rows: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM collab_turns WHERE parent_id = ?1 AND child_id = ?2)",
    )
    .bind(parent_id)
    .bind(child_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(query_err)?;
    if has_rows == 0 {
        let status = enum_token(&legacy_snapshot_status(session.status))?;
        sqlx::query(
            "INSERT INTO collab_turns (
                turn_id, parent_id, child_id, round, status, start_seq, end_seq,
                error, handled_at, created_at, finished_at
             ) VALUES (?, ?, ?, 1, ?, NULL, ?, NULL, ?, ?, ?)",
        )
        .bind(format!("legacy-detach:{child_id}"))
        .bind(parent_id)
        .bind(child_id)
        .bind(status)
        .bind(cutoff)
        .bind(now)
        .bind(session.created_at)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(query_err)?;
    }

    sqlx::query(
        "UPDATE sessions SET parent_id = NULL, updated_at = ?1 WHERE id = ?2 AND parent_id = ?3",
    )
    .bind(now)
    .bind(child_id)
    .bind(parent_id)
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;

    tx.commit().await.map_err(query_err)?;
    session.parent_id = None;
    session.updated_at = now;
    Ok(session)
}
