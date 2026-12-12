//! 协作轮次实时增量事件发布：载荷剥离、持锁无重入广播与精确处理回执通知。

use std::collections::HashSet;

use mesh_protocol::{CollabTurn, CollabTurnStatus, Event, EventEnvelope};
use tokio::sync::MutexGuard;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};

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
