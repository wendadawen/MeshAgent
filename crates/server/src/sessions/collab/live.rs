//! 协作轮次实时增量事件发布：脱敏清洗、持锁无重入广播与精确处理回执通知。

use std::collections::HashSet;

use mesh_protocol::{CollabTurn, CollabTurnStatus, Event, EventEnvelope};
use tokio::sync::MutexGuard;

use crate::sessions::SessionError;
use crate::sessions::collab::{MAX_COLLAB_ERROR_CHARS, truncate_chars};
use crate::sessions::engine::{self, Engine};

/// 清洗协作事件载荷：剥离正文摘要，仅在失败终态保留有界短错误，绝不泄露正文、工具或敏感内容。
pub(super) fn sanitize_collab_turn_event(mut turn: CollabTurn) -> CollabTurn {
    turn.summary = None;
    turn.error = if turn.status == CollabTurnStatus::Error {
        turn.error
            .as_deref()
            .map(|detail| truncate_chars(detail, MAX_COLLAB_ERROR_CHARS))
            .filter(|detail| !detail.is_empty())
    } else {
        None
    };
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
    let clean = sanitize_collab_turn_event(turn);
    let parent_id = clean.parent_id.clone();
    let envelope = engine
        .store
        .append_event(Some(&parent_id), Event::CollabTurnUpdated { turn: clean })
        .await
        .map_err(engine::map_store)?;
    let _ = engine.events.send(envelope.clone());
    Ok(envelope)
}

/// 独立获取 `publish_lock` 落盘并广播单条协作轮次增量事件（调用方严禁已持有 `publish_lock`）。
pub(super) async fn publish_collab_turn(
    engine: &Engine,
    turn: CollabTurn,
) -> Result<EventEnvelope, SessionError> {
    let guard = engine.publish_lock.lock().await;
    publish_collab_turn_locked(engine, &guard, turn).await
}

/// 精确标记明确终态 `turn_ids` 为已处理，并仅为本次真正发生状态变更的持久化轮次发布增量通知。
pub(super) async fn mark_and_publish_handled(
    engine: &Engine,
    parent_id: &str,
    turn_ids: &[String],
    now: i64,
) -> Result<(u64, Vec<CollabTurn>), SessionError> {
    let targets: HashSet<&str> = turn_ids
        .iter()
        .map(String::as_str)
        .filter(|id| !id.trim().is_empty())
        .collect();
    if targets.is_empty() {
        return Ok((0, Vec::new()));
    }
    let already_handled: HashSet<String> = engine
        .store
        .list_collab_turns(parent_id, None, false)
        .await
        .map_err(engine::map_store)?
        .into_iter()
        .filter(|t| t.handled_at.is_some() && targets.contains(t.turn_id.as_str()))
        .map(|t| t.turn_id)
        .collect();

    let updated = engine
        .store
        .mark_collab_turns_handled(parent_id, turn_ids, now)
        .await
        .map_err(engine::map_store)?;
    if updated == 0 {
        return Ok((0, Vec::new()));
    }

    let changed: Vec<CollabTurn> = engine
        .store
        .list_collab_turns(parent_id, None, false)
        .await
        .map_err(engine::map_store)?
        .into_iter()
        .filter(|t| {
            targets.contains(t.turn_id.as_str())
                && !already_handled.contains(&t.turn_id)
                && t.handled_at == Some(now)
                && t.status != CollabTurnStatus::Running
        })
        .collect();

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
    Ok((updated, changed))
}
