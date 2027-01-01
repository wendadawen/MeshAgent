//! 协作轮次实时增量事件发布：载荷剥离、持锁无重入广播与精确处理回执通知。

use mesh_protocol::{CollabTurn, CollabTurnStatus, Event, EventEnvelope};
use tokio::sync::MutexGuard;

use super::{CollabFinish, MAX_COLLAB_ERROR_CHARS};
use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::FinishedTurn;
use crate::sessions::turn::TurnOutcome;
use crate::storage::StoreError;
use crate::util::{now_ms, truncate_chars};

/// 会话终态、协作边界、父轮回执及对应增量一起提交。失败只重试数据库事务。
pub(in crate::sessions) async fn settle_turn_atomic(
    engine: &Engine,
    live: &crate::sessions::live::LiveSession,
    finished: &FinishedTurn,
    boundary: Option<Event>,
    outcome: TurnOutcome,
    collab: Option<CollabFinish<'_>>,
) -> Result<(), SessionError> {
    let mut last = live.persist_gate.lock().await;
    let stale_snapshot = finished.rev <= *last;
    let suppress_notify =
        stale_snapshot && finished.session.unread && !live.inner.lock().await.session.unread;
    let TurnOutcome {
        ok,
        interrupted,
        error,
        usage,
        git_base_sha,
        git_head_sha,
    } = outcome;
    let err_detail = error.as_ref().map(|e| e.detail.clone());
    let turn_finished = Event::TurnFinished {
        turn_id: finished.turn_id.clone(),
        ok,
        interrupted,
        error,
        duration_ms: finished.duration_ms,
        wait_ms: finished.wait_ms,
        model: Some(finished.model_label.clone()),
        provider: Some(finished.provider),
        usage,
        suppress_notify,
        git_base_sha,
        git_head_sha,
    };
    let status = if interrupted {
        CollabTurnStatus::Interrupted
    } else if ok {
        CollabTurnStatus::Done
    } else {
        CollabTurnStatus::Error
    };
    let session_id = finished.session.id.as_str();
    let mut snapshot = finished.session.clone();
    let mut transfers = Vec::new();
    if interrupted && collab.is_some() {
        let mut state = live.inner.lock().await;
        for q in &mut state.pending_questions {
            if q.deferred && q.awaiting_parent {
                q.awaiting_parent = false;
                transfers.push(Event::RequestEscalated {
                    request_id: q.id.clone(),
                });
            }
        }
        crate::sessions::pump::sync_pending_summary(&mut state);
        snapshot
            .pending_summary
            .clone_from(&state.session.pending_summary);
    }
    let mut enriched = (!stale_snapshot).then(|| snapshot.clone());
    if let Some(ref mut s) = enriched {
        engine.enrich_session(s).await;
    }
    let waiting = collab.is_some()
        && ok
        && !interrupted
        && (live
            .inner
            .lock()
            .await
            .pending_questions
            .iter()
            .any(|q| q.deferred)
            || engine
                .waiting_for_background(session_id, &finished.turn_id)
                .await);

    let mut events = Vec::with_capacity(3);
    events.extend(boundary);
    events.extend(transfers);
    if let Some(session) = enriched {
        events.push(Event::SessionUpdated {
            session: Box::new(session),
        });
    }

    events.push(turn_finished);
    let receipts = if ok && !interrupted {
        finished.receipts.as_slice()
    } else {
        &[]
    };
    let turn = if let Some(meta) = collab {
        let existing = engine
            .store
            .get_collab_turn(meta.parent_id, session_id, Some(&finished.turn_id))
            .await
            .map_err(engine::map_store)?;
        if let Some(mut turn) = existing.filter(|t| t.status == CollabTurnStatus::Running) {
            let parent_archived = engine
                .store
                .get_session(meta.parent_id)
                .await
                .map_err(engine::map_store)?
                .is_none_or(|p| p.archived);
            let now = now_ms();
            turn.status = status;
            turn.finished_at = Some(now);
            if waiting || meta.force_handled || interrupted || snapshot.archived || parent_archived
            {
                turn.handled_at = Some(now);
            }
            if status == CollabTurnStatus::Error {
                turn.error = err_detail
                    .map(|s| truncate_chars(&s, MAX_COLLAB_ERROR_CHARS))
                    .filter(|s| !s.is_empty());
            }
            Some(turn)
        } else {
            None
        }
    } else {
        None
    };
    let mut attempt = 0;
    loop {
        let guard = engine.publish_lock.lock().await;
        let result = engine
            .store
            .save_turn_events(
                &snapshot,
                !stale_snapshot,
                events.clone(),
                receipts,
                turn.as_ref(),
            )
            .await;
        match result {
            Ok(saved) => {
                if !stale_snapshot {
                    *last = finished.rev;
                }
                for envelope in saved {
                    let _ = engine.events.send(envelope);
                }
                return Ok(());
            }
            Err(StoreError::Query(err))
                if (turn.is_some() || !receipts.is_empty())
                    && !engine
                        .shutting_down
                        .load(std::sync::atomic::Ordering::SeqCst) =>
            {
                drop(guard);
                // 保留同一轮的提交权，免得存储恢复后只剩 Running，或父轮再次执行。
                // 重试期间不占全局发布锁，停机时最后一次落盘失败则明确返回。
                if attempt == 0 {
                    tracing::warn!(session_id, %err, "协作收尾事务已回滚，稍后重试");
                }
                tokio::time::sleep(std::time::Duration::from_millis(20 << attempt)).await;
                attempt = (attempt + 1).min(6);
            }
            Err(err) => return Err(engine::map_store(err)),
        }
    }
}

/// 剥离协作轮次中的原始错误字符串，仅保留父对话所需的状态与序号边界；
/// 原始错误详情仅在授权后按轮读取或回放时获取。
pub(super) fn strip_collab_turn_payload(mut turn: CollabTurn) -> CollabTurn {
    turn.error = None;
    turn
}

/// 在调用方已持有 `engine.publish_lock` 的前提下，将协作轮次增量归属父会话落盘并立即广播。
/// 通过显式持有锁守卫引用防止重入死锁，并保证序号分配与广播顺序严格一致。
pub(in crate::sessions) async fn publish_collab_turn_locked(
    engine: &Engine,
    _publish_guard: &MutexGuard<'_, ()>,
    turn: CollabTurn,
) -> Result<EventEnvelope, SessionError> {
    if turn.parent_id.trim().is_empty()
        || turn.child_id.trim().is_empty()
        || turn.turn_id.trim().is_empty()
    {
        return Err(SessionError::InvalidInput(
            "协作事件缺少有效的父子会话或轮次标识".into(),
        ));
    }
    let clean = strip_collab_turn_payload(turn);
    let parent_id = clean.parent_id.clone();
    let envelope = engine
        .store
        .append_event(Some(&parent_id), Event::CollabTurnUpdated { turn: clean })
        .await
        .map_err(engine::map_store)?;
    let _ = engine.events.send(envelope.clone());
    Ok(envelope)
}

/// 精确标记明确终态 `turn_ids` 为已处理，并仅为本次由 `UPDATE ... RETURNING` 返回的变更轮次发布增量通知。
pub(super) async fn mark_and_publish_handled(
    engine: &Engine,
    parent_id: &str,
    turn_ids: &[String],
    now: i64,
) -> Result<Vec<CollabTurn>, SessionError> {
    if turn_ids.iter().all(|id| id.trim().is_empty()) {
        return Ok(Vec::new());
    }
    let changed = engine
        .store
        .mark_collab_turns_handled(parent_id, turn_ids, now)
        .await
        .map_err(engine::map_store)?;
    if !changed.is_empty() {
        let guard = engine.publish_lock.lock().await;
        for turn in &changed {
            if let Err(err) = publish_collab_turn_locked(engine, &guard, turn.clone()).await {
                tracing::warn!(
                    parent_id,
                    child_id = %turn.child_id,
                    turn_id = %turn.turn_id,
                    "广播协作处理回执事件失败: {err}"
                );
            }
        }
    }
    Ok(changed)
}
