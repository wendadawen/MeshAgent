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

/// 协作轮次终态参数：由回合终态推导，供 `finalize_collab_turn` 一次性回写。
struct TurnEnd<'a> {
    status: CollabTurnStatus,
    end_seq: Option<u64>,
    err_detail: Option<&'a str>,
    child_archived: bool,
    force_handled: bool,
}

/// 原子收尾回合：在单把 `persist_gate` + `publish_lock` 内落盘 `[boundary?, SessionUpdated, TurnFinished]`，
/// 彻底封堵并发 `mark_session_read` 插入二者之间导致已读会话误弹完成通知；并仅在事件落盘成功后回写协作终态。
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
    let guard = engine.publish_lock.lock().await;
    let mut events = Vec::with_capacity(3);
    events.extend(boundary);
    events.extend(transfers);
    if let Some(session) = enriched {
        events.push(Event::SessionUpdated {
            session: Box::new(session),
        });
    }
    let finish_index = events.len();
    events.push(turn_finished);
    let receipts = if ok && !interrupted {
        finished.receipts.as_slice()
    } else {
        &[]
    };
    let saved = engine
        .store
        .save_turn_finish(&snapshot, !stale_snapshot, events, receipts)
        .await
        .map_err(engine::map_store)?;
    if !stale_snapshot {
        *last = finished.rev;
    }
    let tf_seq = saved.get(finish_index).map(|e| e.seq);
    let collab_res = match collab {
        Some(meta) => {
            let end = TurnEnd {
                status,
                end_seq: tf_seq,
                err_detail: err_detail.as_deref(),
                child_archived: finished.session.archived,
                force_handled: meta.force_handled || waiting,
            };
            finalize_collab_turn(engine, meta.parent_id, session_id, &finished.turn_id, end).await
        }
        None => Ok(None),
    };
    for envelope in saved {
        let _ = engine.events.send(envelope);
    }
    match collab_res {
        Ok(Some(turn)) => {
            publish_collab_turn_locked(engine, &guard, turn).await?;
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                child_id = session_id,
                turn_id = %finished.turn_id,
                "回写协作轮次终态失败: {err}"
            );
            return Err(err);
        }
    }
    Ok(())
}

/// 在单把 `publish_lock` 内落盘 `TurnFinished`、先回写协作终态再广播事件（供协作单测直调）。
#[cfg(test)]
pub(in crate::sessions) async fn publish_turn_finished(
    engine: &Engine,
    finished: &FinishedTurn,
    outcome: TurnOutcome,
    collab: Option<CollabFinish<'_>>,
) -> Result<EventEnvelope, SessionError> {
    let TurnOutcome {
        ok,
        interrupted,
        error,
        usage,
        git_base_sha,
        git_head_sha,
    } = outcome;
    let err_detail = error.as_ref().map(|e| e.detail.clone());
    let event = Event::TurnFinished {
        turn_id: finished.turn_id.clone(),
        ok,
        interrupted,
        error,
        duration_ms: finished.duration_ms,
        wait_ms: finished.wait_ms,
        model: Some(finished.model_label.clone()),
        provider: Some(finished.provider),
        usage,
        suppress_notify: false,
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
    let guard = engine.publish_lock.lock().await;
    let envelope = engine
        .store
        .append_event(Some(session_id), event)
        .await
        .map_err(engine::map_store)?;
    let collab_res = match collab {
        Some(meta) => {
            let end = TurnEnd {
                status,
                end_seq: Some(envelope.seq),
                err_detail: err_detail.as_deref(),
                child_archived: finished.session.archived,
                force_handled: meta.force_handled,
            };
            finalize_collab_turn(engine, meta.parent_id, session_id, &finished.turn_id, end).await
        }
        None => Ok(None),
    };
    let _ = engine.events.send(envelope.clone());
    match collab_res {
        Ok(Some(turn)) => {
            publish_collab_turn_locked(engine, &guard, turn).await?;
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                child_id = session_id,
                turn_id = %finished.turn_id,
                "回写协作轮次终态失败: {err}"
            );
            return Err(err);
        }
    }
    Ok(envelope)
}

/// 按精确 `(parent_id, child_id, turn_id)` 将进行中协作轮次推进到终态；已终态或并发闭合冲突安全忽略。
async fn finalize_collab_turn(
    engine: &Engine,
    parent_id: &str,
    child_id: &str,
    turn_id: &str,
    end: TurnEnd<'_>,
) -> Result<Option<CollabTurn>, SessionError> {
    let TurnEnd {
        status,
        end_seq,
        err_detail,
        child_archived,
        force_handled,
    } = end;
    if status == CollabTurnStatus::Running {
        return Ok(None);
    }
    let Some(existing) = engine
        .store
        .get_collab_turn(parent_id, child_id, Some(turn_id))
        .await
        .map_err(engine::map_store)?
    else {
        return Ok(None);
    };
    if existing.status != CollabTurnStatus::Running {
        return Ok(None);
    }
    let parent_archived = engine
        .store
        .get_session(parent_id)
        .await
        .map_err(engine::map_store)?
        .is_none_or(|p| p.archived);
    let now = now_ms();
    let handled_at = if force_handled
        || status == CollabTurnStatus::Interrupted
        || child_archived
        || parent_archived
    {
        Some(now)
    } else {
        existing.handled_at
    };
    let clamped_end = match (existing.start_seq, end_seq) {
        (Some(start), Some(end)) if end < start => Some(start),
        (_, end) => end,
    };
    let error = if status == CollabTurnStatus::Error {
        err_detail
            .map(|d| truncate_chars(d, MAX_COLLAB_ERROR_CHARS))
            .filter(|d| !d.is_empty())
    } else {
        None
    };
    let updated = CollabTurn {
        status,
        end_seq: clamped_end,
        summary: None,
        error,
        handled_at,
        finished_at: Some(now),
        ..existing
    };
    match engine.store.upsert_collab_turn(&updated).await {
        Ok(saved) => Ok(Some(saved)),
        Err(StoreError::Conflict(reason)) => {
            if status != CollabTurnStatus::Interrupted && (child_archived || parent_archived) {
                tracing::warn!(
                    parent_id,
                    child_id,
                    turn_id,
                    ?status,
                    child_archived,
                    parent_archived,
                    %reason,
                    "归档并发阻断协作终态落盘（若存储层未放行已归档收尾，轮次可能被后续归档标为 Interrupted）"
                );
            } else {
                tracing::debug!(parent_id, child_id, turn_id, %reason, "协作轮次已被并发闭合，跳过覆盖");
            }
            Ok(None)
        }
        Err(err) => Err(engine::map_store(err)),
    }
}

/// 剥离协作轮次中的正文摘要与原始错误字符串，仅保留父对话所需的状态与序号边界；
/// 原始错误详情仅在授权后按轮读取或回放时获取。
pub(super) fn strip_collab_turn_payload(mut turn: CollabTurn) -> CollabTurn {
    turn.summary = None;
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
