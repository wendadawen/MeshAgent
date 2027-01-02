//! 协作轮次持久化、处理回执、父子查询与自动继续暂停标记。

mod transaction;
use std::collections::HashSet;

use mesh_protocol::{CollabTurn, CollabTurnStatus, Session};
use sqlx::{FromRow, Row, Sqlite, Transaction};

use super::SqliteStore;
use super::codec::{
    COLLAB_TURN_COLS, CollabTurnRow, SESSION_COLS, decode_session_rows, opt_u64, parse_enum,
    query_err,
};
use crate::storage::StoreError;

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
    if turn.status == CollabTurnStatus::Done && turn.error.is_some() {
        return Err(StoreError::Codec(
            "已完成（done）状态的协作轮次不能携带 error 字段".into(),
        ));
    }
    Ok(())
}

async fn verify_collab_ownership(
    tx: &mut Transaction<'_, Sqlite>,
    parent_id: &str,
    child_id: &str,
    allow_archived: bool,
) -> Result<(), StoreError> {
    let ownership: Option<(Option<String>, i64, Option<String>, i64)> = sqlx::query_as(
        "SELECT p.parent_id, p.archived, c.parent_id, c.archived \
         FROM sessions p JOIN sessions c ON c.id = ?2 WHERE p.id = ?1",
    )
    .bind(parent_id)
    .bind(child_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(query_err)?;
    let Some((p_parent, p_archived, c_parent, c_archived)) = ownership else {
        return Err(StoreError::Conflict("协作轮次的父或子会话不存在".into()));
    };
    if p_parent.is_some() || (!allow_archived && p_archived != 0) {
        return Err(StoreError::Conflict(
            "协作轮次的父会话必须为未归档顶层会话".into(),
        ));
    }
    if c_parent.as_deref() != Some(parent_id) || (!allow_archived && c_archived != 0) {
        return Err(StoreError::Conflict(
            "协作轮次的子会话不属于该父会话或已归档".into(),
        ));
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

impl SqliteStore {
    pub async fn list_child_sessions(
        &self,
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
        let rows = sqlx::query(&sql)
            .bind(parent_id)
            .fetch_all(&self.pool)
            .await
            .map_err(query_err)?;
        decode_session_rows(rows)
    }

    pub(crate) async fn running_collab_children(
        &self,
        pid: &str,
    ) -> Result<Vec<String>, StoreError> {
        sqlx::query_scalar(
            "SELECT child_id FROM collab_turns WHERE parent_id=? AND status='running'",
        )
        .bind(pid)
        .fetch_all(&self.pool)
        .await
        .map_err(query_err)
    }

    pub(crate) async fn pause_pending_collaboration(&self) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE sessions SET auto_continue_paused=1 WHERE archived=0 AND id IN
            (SELECT parent_id FROM collab_turns WHERE handled_at IS NULL)",
        )
        .execute(&self.pool)
        .await
        .map_err(query_err)?;
        Ok(())
    }

    pub(crate) async fn pending_collab_parents(
        &self,
        after: u64,
    ) -> Result<HashSet<String>, StoreError> {
        let ids:Vec<String>=sqlx::query_scalar("SELECT DISTINCT parent_id FROM collab_turns t
            WHERE handled_at IS NULL AND status IN ('done','error') AND
            (?1=0 OR end_seq>?1 OR EXISTS(SELECT 1 FROM events e WHERE e.session_id=t.parent_id AND e.event_type='turn_finished' AND e.seq>?1))")
            .bind(super::codec::as_i64(after,"after")?).fetch_all(&self.pool).await.map_err(query_err)?;
        Ok(ids.into_iter().collect())
    }

    pub async fn is_auto_continue_paused(&self, session_id: &str) -> Result<bool, StoreError> {
        let paused: Option<i64> =
            sqlx::query_scalar("SELECT auto_continue_paused FROM sessions WHERE id = ?")
                .bind(session_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(query_err)?;
        Ok(paused.is_some_and(|flag| flag != 0))
    }

    pub async fn set_auto_continue_paused(
        &self,
        session_id: &str,
        paused: bool,
    ) -> Result<bool, StoreError> {
        let res = sqlx::query("UPDATE sessions SET auto_continue_paused = ? WHERE id = ?")
            .bind(i64::from(paused))
            .bind(session_id)
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn try_pause_auto_continue(&self, session_id: &str) -> Result<bool, StoreError> {
        let res = sqlx::query(
            "UPDATE sessions SET auto_continue_paused = 1 \
             WHERE id = ? AND auto_continue_paused = 0",
        )
        .bind(session_id)
        .execute(&self.pool)
        .await
        .map_err(query_err)?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn upsert_collab_turn(&self, turn: &CollabTurn) -> Result<CollabTurn, StoreError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        let saved = Self::upsert_turn_tx(&mut tx, turn).await?;
        tx.commit().await.map_err(query_err)?;
        Ok(saved)
    }

    /// 指定 `turn_id` 时走主键直查精确取该轮；否则取该父子对最近一轮。
    pub async fn get_collab_turn(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: Option<&str>,
    ) -> Result<Option<CollabTurn>, StoreError> {
        let filter = if turn_id.is_some() {
            "AND turn_id = ?3"
        } else {
            "ORDER BY created_at DESC, round DESC, turn_id DESC LIMIT 1"
        };
        let sql = format!(
            "SELECT {COLLAB_TURN_COLS} FROM collab_turns WHERE parent_id=?1 AND child_id=?2 {filter}"
        );
        let mut query = sqlx::query_as(&sql).bind(parent_id).bind(child_id);
        if let Some(id) = turn_id {
            query = query.bind(id);
        }
        let row = query.fetch_optional(&self.pool).await.map_err(query_err)?;
        row.map(CollabTurnRow::into_turn).transpose()
    }

    pub async fn next_collab_round(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: &str,
    ) -> Result<Option<u32>, StoreError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        let (max_round, exists): (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(MAX(round), 0), \
                    EXISTS(SELECT 1 FROM collab_turns WHERE turn_id = ?3) \
             FROM collab_turns WHERE parent_id = ?1 AND child_id = ?2",
        )
        .bind(parent_id)
        .bind(child_id)
        .bind(turn_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(query_err)?;
        tx.commit().await.map_err(query_err)?;
        if exists != 0 {
            return Ok(None);
        }
        let round = u32::try_from(max_round)
            .map_err(|_| StoreError::Codec("round数值无效".into()))?
            .checked_add(1)
            .ok_or_else(|| StoreError::Conflict("协作轮次轮号已达到上限 u32::MAX".into()))?;
        Ok(Some(round))
    }

    /// 返回当前在持久化表中仍有运行中协作轮次的全部顶层父会话编号（命中 `idx_collab_turns_running` 索引）。
    pub async fn list_running_collab_parent_ids(&self) -> Result<HashSet<String>, StoreError> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT parent_id FROM collab_turns WHERE status = 'running'",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(query_err)?;
        Ok(rows.into_iter().collect())
    }

    pub async fn list_collab_turns(
        &self,
        parent_id: &str,
        child_id: Option<&str>,
        unhandled_only: bool,
    ) -> Result<Vec<CollabTurn>, StoreError> {
        let mut sql = format!("SELECT {COLLAB_TURN_COLS} FROM collab_turns WHERE parent_id = ?1");
        if child_id.is_some() {
            sql.push_str(" AND child_id = ?2");
        }
        if unhandled_only {
            sql.push_str(" AND handled_at IS NULL");
        }
        sql.push_str(" ORDER BY created_at ASC, round ASC, turn_id ASC");
        let mut query = sqlx::query(&sql).bind(parent_id);
        if let Some(id) = child_id {
            query = query.bind(id);
        }
        let rows = query.fetch_all(&self.pool).await.map_err(query_err)?;
        let mut turns = Vec::with_capacity(rows.len());
        for row in rows {
            let decoded = CollabTurnRow::from_row(&row)
                .map_err(query_err)
                .and_then(CollabTurnRow::into_turn);
            match decoded {
                Ok(turn) => turns.push(turn),
                Err(err) => {
                    let tid: Option<String> = row.try_get("turn_id").ok();
                    tracing::warn!(
                        turn_id = tid.as_deref().unwrap_or("?"),
                        "跳过无法解码的协作轮次行：{err}"
                    );
                }
            }
        }
        Ok(turns)
    }

    pub async fn mark_collab_turns_handled(
        &self,
        parent_id: &str,
        turn_ids: &[String],
        now: i64,
    ) -> Result<Vec<CollabTurn>, StoreError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        let updated = Self::ack_tx(&mut tx, parent_id, turn_ids, now).await?;
        tx.commit().await.map_err(query_err)?;
        Ok(updated)
    }

    pub(super) async fn ack_tx(
        tx: &mut Transaction<'_, Sqlite>,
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
        let mut updated = Vec::new();
        for turn_id in turn_ids {
            if turn_id.trim().is_empty() || !seen.insert(turn_id.as_str()) {
                continue;
            }
            let row: Option<CollabTurnRow> = sqlx::query_as(&sql)
                .bind(now)
                .bind(turn_id)
                .bind(parent_id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(query_err)?;
            if let Some(row) = row {
                updated.push(row.into_turn()?);
            }
        }
        Ok(updated)
    }

    /// 归档顶层父会话：单事务闭合其全部遗留 `Running` 轮次并标记该父会话全部未处理轮次为已处理。
    pub async fn close_and_handle_parent_collab_turns(
        &self,
        parent_id: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        close_running_turns(&mut tx, Some(parent_id), "[]", now).await?;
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
}

/// 闭合遗留 `Running` 轮次为 `interrupted` 并标记已处理；既有终态不变。
/// `parent_id = None` 为启动恢复（全部轮次），否则仅限该父会话。
/// 未起步（`start_seq` 为空）的轮次固定 `end_seq = 0`，避免吸入前序、直聊或之后产生的事件。
pub(super) async fn close_running_turns(
    tx: &mut Transaction<'_, Sqlite>,
    parent_id: Option<&str>,
    keep_turns_json: &str,
    now: i64,
) -> Result<(), StoreError> {
    // 上次运行已写入的真实结束事件优先，不能把直聊或其他轮的终态套到该轮。
    if parent_id.is_none() {
        let rows:Vec<(String,i64,i64,String)>=sqlx::query_as(
            "SELECT t.turn_id,e.seq,e.ts,e.payload_json FROM collab_turns t
             JOIN events e ON e.session_id=t.child_id AND e.event_type='turn_finished' AND e.seq>=t.start_seq
             WHERE t.status='running' AND json_valid(e.payload_json)
               AND json_extract(e.payload_json,'$.turn_id')=t.turn_id ORDER BY e.seq"
        ).fetch_all(&mut **tx).await.map_err(query_err)?;
        for (id, seq, at, raw) in rows {
            let Ok(mesh_protocol::Event::TurnFinished {
                ok,
                interrupted: false,
                error,
                ..
            }) = serde_json::from_str(&raw)
            else {
                continue;
            };
            let detail = error
                .filter(|_| !ok)
                .map(|e| crate::util::truncate_chars(&e.detail, 512));
            sqlx::query("UPDATE collab_turns SET status=?,end_seq=?,finished_at=?,error=? WHERE turn_id=? AND status='running'")
                .bind(if ok{"done"}else{"error"}).bind(seq).bind(at).bind(detail).bind(id)
                .execute(&mut **tx).await.map_err(query_err)?;
        }
    }
    let base = "UPDATE collab_turns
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
             finished_at = COALESCE(finished_at, ?1),
             handled_at = COALESCE(handled_at, ?1)";
    match parent_id {
        Some(pid) => {
            sqlx::query(&format!(
                "{base} WHERE status = 'running' AND parent_id = ?2"
            ))
            .bind(now)
            .bind(pid)
            .execute(&mut **tx)
            .await
            .map_err(query_err)?;
        }
        None => {
            sqlx::query(&format!(
                "{base} WHERE status = 'running' \
                 AND turn_id NOT IN (SELECT value FROM json_each(?2))"
            ))
            .bind(now)
            .bind(keep_turns_json)
            .execute(&mut **tx)
            .await
            .map_err(query_err)?;
        }
    }
    Ok(())
}

#[cfg(test)]
impl SqliteStore {
    pub(crate) async fn test_collab_sql(&self, sql: &str) -> Result<(), StoreError> {
        sqlx::query(sql)
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        Ok(())
    }
}
