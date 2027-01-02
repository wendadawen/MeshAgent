//! 启动恢复事务：复位忙碌会话、补发中断收尾/队列搁置/待处理审批提问终态事件，单行损坏不拖垮全局恢复。

use std::collections::HashSet;

use mesh_protocol::{ApprovalDecision, DecisionActor, ErrorCode, ErrorPayload, Event, Session};
use sqlx::{FromRow, Row, Sqlite, Transaction};

use super::SqliteStore;
use super::attachments::encode_for_storage;
use super::codec::{SESSION_COLS, SessionRow, codec_err, insert_prepared_event, query_err};
use super::collab::close_running_turns;
use super::search::set_meta_tx;
use crate::storage::StoreError;

const QUEUE_SCAN_BATCH: i64 = 64;
const RECOVERY_WATERMARK_KEY: &str = "recovery_watermark_seq";

/// 从最近到最早分页检查会话的 `queue_updated` 事件，跳过损坏 JSON，
/// 以最新一条合法记录判断重启前是否残留非空或暂停中的内存队列。
async fn session_needs_queue_recovery(
    tx: &mut Transaction<'_, Sqlite>,
    session_id: &str,
) -> Result<bool, StoreError> {
    let mut cursor = i64::MAX;
    loop {
        let rows = sqlx::query(
            "SELECT seq, payload_json FROM events \
             WHERE session_id = ?1 AND event_type = 'queue_updated' AND seq < ?2 \
             ORDER BY seq DESC LIMIT ?3",
        )
        .bind(session_id)
        .bind(cursor)
        .bind(QUEUE_SCAN_BATCH)
        .fetch_all(&mut **tx)
        .await
        .map_err(query_err)?;
        let exhausted = (rows.len() as i64) < QUEUE_SCAN_BATCH;
        let mut last_seq = None;
        for row in rows {
            let seq = match row.try_get::<i64, _>("seq") {
                Ok(s) => s,
                Err(err) => {
                    tracing::warn!(session_id, "跳过 seq 损坏的 queue_updated 行：{err}");
                    continue;
                }
            };
            last_seq = Some(seq);
            let Ok(raw) = row.try_get::<String, _>("payload_json") else {
                tracing::warn!(session_id, seq, "跳过 payload_json 损坏的 queue_updated 行");
                continue;
            };
            match serde_json::from_str::<Event>(&raw) {
                Ok(Event::QueueUpdated { queue, held }) => {
                    return Ok(!queue.is_empty() || held);
                }
                Ok(_) | Err(_) => {
                    tracing::warn!(session_id, seq, "跳过无法解码的 queue_updated 事件");
                }
            }
        }
        if exhausted {
            return Ok(false);
        }
        match last_seq {
            Some(seq) if seq < cursor => cursor = seq,
            _ => return Ok(false),
        }
    }
}

/// 收集指定会话中尚无对应终态事件的审批与提问 ID，重启后补发终态收敛增量重连端状态。
async fn unresolved_pending_ids(
    tx: &mut Transaction<'_, Sqlite>,
    session_id: &str,
) -> Result<(Vec<String>, Vec<String>), StoreError> {
    let mut pending_approvals: Vec<String> = Vec::new();
    let mut seen_approvals: HashSet<String> = HashSet::new();
    let mut resolved_approvals: HashSet<String> = HashSet::new();
    let mut pending_questions: Vec<String> = Vec::new();
    let mut seen_questions: HashSet<String> = HashSet::new();
    let mut resolved_questions: HashSet<String> = HashSet::new();

    for (req_type, res_type) in [
        ("approval_requested", "approval_resolved"),
        ("question_requested", "question_resolved"),
    ] {
        let rows = sqlx::query(
            "SELECT event_type, payload_json FROM events \
             WHERE session_id = ?1 AND event_type IN (?2, ?3) \
             ORDER BY seq ASC",
        )
        .bind(session_id)
        .bind(req_type)
        .bind(res_type)
        .fetch_all(&mut **tx)
        .await
        .map_err(query_err)?;
        for row in rows {
            let (Ok(kind), Ok(raw)) = (
                row.try_get::<String, _>("event_type"),
                row.try_get::<String, _>("payload_json"),
            ) else {
                continue;
            };
            let Ok(event) = serde_json::from_str::<Event>(&raw) else {
                continue;
            };
            match (kind.as_str(), event) {
                ("approval_requested", Event::ApprovalRequested { request }) => {
                    if seen_approvals.insert(request.id.clone()) {
                        pending_approvals.push(request.id);
                    }
                }
                ("approval_resolved", Event::ApprovalResolved { approval_id, .. }) => {
                    resolved_approvals.insert(approval_id);
                }
                ("question_requested", Event::QuestionRequested { request }) => {
                    // deferred 异步提问在回合结束与 Hub 重启后均应保留卡片，仅终结依赖旧活进程句柄的提问。
                    if !request.deferred && seen_questions.insert(request.id.clone()) {
                        pending_questions.push(request.id);
                    }
                }
                ("question_resolved", Event::QuestionResolved { question_id, .. }) => {
                    resolved_questions.insert(question_id);
                }
                _ => {}
            }
        }
    }

    pending_approvals.retain(|id| !resolved_approvals.contains(id));
    pending_questions.retain(|id| !resolved_questions.contains(id));
    Ok((pending_approvals, pending_questions))
}

async fn emit_queue_and_pending_cleanup(
    store: &SqliteStore,
    tx: &mut Transaction<'_, Sqlite>,
    session_id: &str,
) -> Result<(), StoreError> {
    if session_needs_queue_recovery(tx, session_id).await? {
        let recovered_queue = encode_for_storage(
            &store.pool,
            &store.blob_tracker,
            None,
            super::pending::recover_queue(tx, session_id).await?,
        )
        .await?;
        insert_prepared_event(&mut **tx, Some(session_id), recovered_queue).await?;
    }
    let (approvals, questions) = unresolved_pending_ids(tx, session_id).await?;
    for approval_id in approvals {
        let ev = encode_for_storage(
            &store.pool,
            &store.blob_tracker,
            None,
            Event::ApprovalResolved {
                approval_id,
                decision: ApprovalDecision::Deny,
            },
        )
        .await?;
        insert_prepared_event(&mut **tx, Some(session_id), ev).await?;
    }
    for question_id in questions {
        let ev = encode_for_storage(
            &store.pool,
            &store.blob_tracker,
            None,
            Event::QuestionResolved {
                question_id,
                answer: "Hub 重启，提问已中断".into(),
                resolved_by: DecisionActor::Human,
            },
        )
        .await?;
        insert_prepared_event(&mut **tx, Some(session_id), ev).await?;
    }
    Ok(())
}

impl SqliteStore {
    /// 启动恢复：在单个 `BEGIN IMMEDIATE` 事务内复位忙碌会话、逐行容错解码 `RETURNING`（单条坏行不拖垮其余健康会话）、
    /// 落盘中断收尾事件、搁置队列并清理待处理审批提问、同步落库 `SessionUpdated(Idle)` 并闭合运行中协作轮次。
    /// `waiting` 是仍在等待自动继续的 `(会话, 轮次)`，原样保留。
    pub async fn reset_busy_sessions(
        &self,
        now: i64,
        waiting: &[(String, String)],
    ) -> Result<Vec<String>, StoreError> {
        let kept_sessions: Vec<&str> = waiting.iter().map(|(sid, _)| sid.as_str()).collect();
        let kept_turns: Vec<&str> = waiting.iter().map(|(_, turn)| turn.as_str()).collect();
        let kept_sessions_json = serde_json::to_string(&kept_sessions).map_err(codec_err)?;
        let kept_turns_json = serde_json::to_string(&kept_turns).map_err(codec_err)?;
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        // 先归档历史 0 轮孤儿子会话（启动前已处于 idle 且 collab_turns 无任何轮次记录），
        // 避免误伤崩溃前正在运行、尚未落盘首轮的活跃子会话。
        let orphan_sql = format!(
            "UPDATE sessions SET archived = 1, updated_at = ?1 \
             WHERE parent_id IS NOT NULL AND archived = 0 AND status = 'idle' \
               AND NOT EXISTS (SELECT 1 FROM collab_turns t WHERE t.child_id = sessions.id) \
             RETURNING {SESSION_COLS}"
        );
        let orphan_rows = sqlx::query(&orphan_sql)
            .bind(now)
            .fetch_all(&mut *tx)
            .await
            .map_err(query_err)?;
        for row in orphan_rows {
            let Ok(session) = SessionRow::from_row(&row)
                .map_err(query_err)
                .and_then(SessionRow::into_session)
            else {
                tracing::warn!("启动恢复跳过无法解码的 0 轮孤儿子会话行");
                continue;
            };
            let prepared_orphan = encode_for_storage(
                &self.pool,
                &self.blob_tracker,
                None,
                Event::SessionUpdated {
                    session: Box::new(session),
                },
            )
            .await?;
            insert_prepared_event(&mut *tx, None, prepared_orphan).await?;
        }

        let update_sql = format!(
            "UPDATE sessions SET status = 'idle', updated_at = ? \
             WHERE status IN ('running', 'waiting_approval') \
               AND id NOT IN (SELECT value FROM json_each(?2)) RETURNING {SESSION_COLS}"
        );
        let rows = sqlx::query(&update_sql)
            .bind(now)
            .bind(&kept_sessions_json)
            .fetch_all(&mut *tx)
            .await
            .map_err(query_err)?;
        let mut recovered: Vec<(String, Option<Session>)> = Vec::with_capacity(rows.len());
        for row in rows {
            let id = match row.try_get::<String, _>("id") {
                Ok(id) => id,
                Err(err) => {
                    tracing::warn!("启动恢复跳过无法读取 id 的忙碌会话行：{err}");
                    continue;
                }
            };
            let decoded = SessionRow::from_row(&row)
                .map_err(query_err)
                .and_then(SessionRow::into_session);
            let session_opt = match decoded {
                Ok(s) => Some(s),
                Err(err) => {
                    tracing::warn!(
                        session_id = %id,
                        "启动恢复检测到损坏的忙碌会话行，仍补发中断收尾并跳过 SessionUpdated 快照：{err}"
                    );
                    None
                }
            };
            recovered.push((id, session_opt));
        }

        let mut envelopes = Vec::with_capacity(recovered.len());
        let mut ids = Vec::with_capacity(recovered.len());
        let mut handled_set: HashSet<String> =
            kept_sessions.iter().map(|id| (*id).to_owned()).collect();
        for (id, session_opt) in recovered {
            let tail:Option<String>=sqlx::query_scalar(
              "SELECT payload_json FROM events WHERE session_id=? AND event_type IN ('turn_started','turn_finished') ORDER BY seq DESC LIMIT 1")
                .bind(&id).fetch_optional(&mut *tx).await.map_err(query_err)?;
            if let Some(Event::TurnStarted { turn_id, .. }) =
                tail.and_then(|s| serde_json::from_str(&s).ok())
            {
                let finish_event = Event::TurnFinished {
                    turn_id,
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
                    suppress_notify: false,
                    git_base_sha: None,
                    git_head_sha: None,
                    unseen_steers: Vec::new(),
                };
                let prepared_finish =
                    encode_for_storage(&self.pool, &self.blob_tracker, None, finish_event).await?;
                let finish_env =
                    insert_prepared_event(&mut *tx, Some(&id), prepared_finish).await?;

                envelopes.push((id.clone(), finish_env));
            } else {
                tracing::warn!(session_id=%id,"忙碌会话缺少未结束的轮次，仅复位状态");
            }
            // 仍在待发队列中的回答继续占位。其余未确认的投递随原轮中断，增量重连端也要重新开放答题。
            let released:Vec<String>=sqlx::query_scalar(
                "SELECT payload_json FROM events WHERE seq IN (
                   SELECT MAX(seq) FROM events WHERE session_id=?1
                     AND event_type IN ('answer_pending','question_resolved') AND json_valid(payload_json)
                   GROUP BY json_extract(payload_json,'$.question_id')
                 ) AND event_type='answer_pending' AND NOT EXISTS (
                   SELECT 1 FROM pending_messages p WHERE p.session_id=?1
                     AND p.question_id=json_extract(events.payload_json,'$.question_id')
                 )")
                .bind(&id).fetch_all(&mut *tx).await.map_err(query_err)?;
            for raw in released {
                if let Ok(Event::AnswerPending {
                    question_id,
                    pending: true,
                }) = serde_json::from_str(&raw)
                {
                    let prepared = encode_for_storage(
                        &self.pool,
                        &self.blob_tracker,
                        None,
                        Event::AnswerPending {
                            question_id,
                            pending: false,
                        },
                    )
                    .await?;
                    insert_prepared_event(&mut *tx, Some(&id), prepared).await?;
                }
            }
            emit_queue_and_pending_cleanup(self, &mut tx, &id).await?;

            // 若会话快照解码成功，则以全局作用域落库最新 `Idle` 快照以便增量重连端立刻收敛。
            if let Some(session) = session_opt {
                let prepared_session = encode_for_storage(
                    &self.pool,
                    &self.blob_tracker,
                    None,
                    Event::SessionUpdated {
                        session: Box::new(session),
                    },
                )
                .await?;
                insert_prepared_event(&mut *tx, None, prepared_session).await?;
            }

            handled_set.insert(id.clone());

            ids.push(id);
        }

        // V50-053 / V50-1006: 对崩溃前已落入 idle/error 但仍持有残留暂停队列或未决审批提问的会话一并清理；
        // 借助 meta.recovery_watermark_seq 仅增量扫描上次恢复之后产生相关事件的会话，避免全库重扫。
        let max_seq_before: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM events")
            .fetch_one(&mut *tx)
            .await
            .map_err(query_err)?;
        let raw_watermark: Option<String> = sqlx::query("SELECT value FROM meta WHERE key = ?1")
            .bind(RECOVERY_WATERMARK_KEY)
            .fetch_optional(&mut *tx)
            .await
            .map_err(query_err)?
            .and_then(|row| row.try_get::<String, _>("value").ok());
        let watermark = raw_watermark
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|&w| w > 0 && w <= max_seq_before)
            .unwrap_or(0);
        let other_ids: Vec<String> = if watermark > 0 {
            sqlx::query_scalar(
                "SELECT DISTINCT e.session_id FROM events e \
                 JOIN sessions s ON s.id = e.session_id \
                 WHERE e.seq > ?1 \
                   AND e.event_type IN ('queue_updated', 'approval_requested', 'question_requested')",
            )
            .bind(watermark)
            .fetch_all(&mut *tx)
            .await
            .map_err(query_err)?
        } else {
            sqlx::query_scalar(
                "SELECT s.id FROM sessions s \
                 WHERE EXISTS ( \
                     SELECT 1 FROM events e \
                     WHERE e.session_id = s.id \
                       AND e.event_type IN ('queue_updated', 'approval_requested', 'question_requested') \
                 )",
            )
            .fetch_all(&mut *tx)
            .await
            .map_err(query_err)?
        };
        for other_id in other_ids {
            if handled_set.insert(other_id.clone()) {
                emit_queue_and_pending_cleanup(self, &mut tx, &other_id).await?;
            }
        }

        close_running_turns(&mut tx, None, &kept_turns_json, now).await?;
        let new_watermark: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM events")
            .fetch_one(&mut *tx)
            .await
            .map_err(query_err)?;
        set_meta_tx(&mut tx, RECOVERY_WATERMARK_KEY, &new_watermark.to_string()).await?;
        tx.commit().await.map_err(query_err)?;
        for (id, env) in envelopes {
            self.search.enqueue_event(Some(&id), env.seq, &env.event);
        }
        Ok(ids)
    }
}
