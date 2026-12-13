//! 协作生命周期事务：启动恢复时闭合遗留运行中轮次。

use sqlx::{Sqlite, Transaction};

use super::codec::query_err;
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
