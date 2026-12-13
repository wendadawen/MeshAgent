//! 协作生命周期事务：启动恢复闭合与原子脱离截断。

use mesh_protocol::Session;
use sqlx::{Sqlite, SqlitePool, Transaction};

use super::codec::{SESSION_COLS, SessionRow, as_i64, query_err};
use crate::storage::traits::StoreError;

/// 启动恢复：仅将遗留 `Running` 轮次闭合为 `Interrupted`，不触碰既有终态与 `handled_at`。
/// 新建未起步轮次（`start_seq IS NULL` 且无显式 `end_seq`）固定 `end_seq = 0`，避免吸入前序或直聊事件。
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

/// 原子脱离未归档子会话并截断旧可读范围：无派工轮次不补造快照，未起步轮次固定 `end_seq = 0`。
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
           AND end_seq IS NULL AND start_seq IS NOT NULL",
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
             end_seq = COALESCE(end_seq, CASE WHEN start_seq IS NULL THEN 0 ELSE ?1 END),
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
        "UPDATE collab_turns
         SET end_seq = CASE WHEN start_seq IS NULL THEN 0 ELSE ?1 END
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
