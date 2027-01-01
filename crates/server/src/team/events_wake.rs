//! 协作子提问唤醒、兜底超时上报重试与模型授权失权上报。

use std::sync::Arc;
use std::sync::atomic::Ordering;

use mesh_protocol::SessionStatus;
use tokio::sync::MutexGuard;
use tracing::{debug, warn};

use crate::sessions::{PendingCollabQuestion, SessionError};
use crate::team::prompts::format_question_wake_prompt;
use crate::team::{QuestionKey, TeamCoordinator};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WakeOutcome {
    /// 本次调用已成功唤醒父会话（兜底超时上报定时器已按提问去重挂载）。
    Notified,
    /// 该提问已由并发路径唤醒过。
    AlreadyNotified,
    /// 父会话处于运行/待审批回合暂缓唤醒（兜底超时上报定时器已按提问去重挂载）。
    Busy,
    /// 提问已结束或已立即上报给人。
    Ended,
}

fn key(item: &PendingCollabQuestion) -> QuestionKey {
    (
        item.child_id.clone(),
        item.request_id.clone(),
        item.created_at,
    )
}

pub(super) async fn on_child_question(
    coord: &Arc<TeamCoordinator>,
    child_id: String,
    request_id: String,
    created_at: i64,
) {
    let Ok(child) = coord.sessions.get_session(&child_id).await else {
        return;
    };
    let Some(parent_id) = child.parent_id.filter(|_| !child.archived) else {
        escalate(coord, &(child_id, request_id, created_at)).await;
        return;
    };
    let Some(question) = coord
        .sessions
        .list_collab_pending_questions_for_child(&child_id)
        .await
        .into_iter()
        .find(|q| q.request_id == request_id && q.created_at == created_at)
    else {
        return;
    };
    let outcome = try_wake_question(coord, &question).await;
    // 父轮次可能刚好在唤醒返回 Busy 之间结束，复查一次空闲态避免干等。
    if outcome == WakeOutcome::Busy
        && coord
            .sessions
            .get_session(&parent_id)
            .await
            .is_ok_and(|p| p.status == SessionStatus::Idle)
    {
        try_wake_pending_question_for_parent(coord, &parent_id).await;
    }
}

async fn escalate_or_retry(coord: &TeamCoordinator, item: &PendingCollabQuestion) {
    let k = key(item);
    if coord.track_question(&k).is_some() {
        coord.escalate_tracked(&k).await;
    }
}

/// 将子提问上报给人；失败返回 `false` 并保留待决/去重态由退避定时器重试。
pub(super) async fn escalate(
    coord: &TeamCoordinator,
    (child_id, request_id, created_at): &QuestionKey,
) -> bool {
    if coord.is_stopping() {
        return false;
    }
    #[cfg(test)]
    {
        let mut q = crate::util::lock_unpoisoned(&coord.questions);
        if q.fail_escalate_remaining > 0 {
            q.fail_escalate_remaining -= 1;
            return false;
        }
    }
    match coord
        .sessions
        .escalate_question_generation(child_id, request_id, *created_at)
        .await
    {
        Ok(_) => true,
        Err(err) => {
            warn!(child_id, request_id, "子提问上报给人失败: {err}");
            false
        }
    }
}

pub(super) async fn try_wake_question(
    coord: &Arc<TeamCoordinator>,
    item: &PendingCollabQuestion,
) -> WakeOutcome {
    coord.track_question(&key(item));
    let lock = coord.parent_wake_locks.get_or_create(&item.parent_id);
    let outcome = {
        let guard = lock.lock().await;
        try_wake_question_locked(coord, item, &guard).await
    };
    drop(lock);
    coord.parent_wake_locks.prune(&item.parent_id);
    outcome
}

async fn try_wake_question_locked(
    coord: &Arc<TeamCoordinator>,
    item: &PendingCollabQuestion,
    _wake_guard: &MutexGuard<'_, ()>,
) -> WakeOutcome {
    let key = key(item);
    let Some((notified, deadline)) = coord.track_question(&key) else {
        return WakeOutcome::Ended;
    };
    if !coord.delegation_enabled.load(Ordering::SeqCst)
        || deadline <= tokio::time::Instant::now()
        || !coord
            .sessions
            .child_model_configured(&item.child_id)
            .await
            .unwrap_or(false)
    {
        coord.escalate_tracked(&key).await;
        return WakeOutcome::Ended;
    }
    if notified {
        return WakeOutcome::AlreadyNotified;
    }
    match coord
        .sessions
        .try_collab_wake_for_question(
            &item.parent_id,
            &item.child_id,
            &item.request_id,
            item.created_at,
            || {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                (!remaining.is_zero()).then(|| {
                    format_question_wake_prompt(item, remaining.as_secs_f64().ceil() as u64)
                })
            },
        )
        .await
    {
        Ok(true) => {
            coord.mark_notified(&key);
            WakeOutcome::Notified
        }
        Err(SessionError::Busy) => WakeOutcome::Busy,
        Ok(false) => {
            coord.clear_question_key(&key);
            WakeOutcome::Ended
        }
        Err(err) => {
            coord.clear_question_key(&key);
            debug!(parent = %item.parent_id, "路由子提问失败，转人工: {err}");
            escalate_or_retry(coord, item).await;
            WakeOutcome::Ended
        }
    }
}

pub(super) async fn try_wake_pending_question_for_parent(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
) -> bool {
    let lock = coord.parent_wake_locks.get_or_create(parent_id);
    let woken = {
        let guard = lock.lock().await;
        try_wake_pending_question_for_parent_locked(coord, parent_id, &guard).await
    };
    drop(lock);
    coord.parent_wake_locks.prune(parent_id);
    woken
}

pub(super) async fn try_wake_pending_question_for_parent_locked(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    wake_guard: &MutexGuard<'_, ()>,
) -> bool {
    if !coord.delegation_enabled.load(Ordering::SeqCst) {
        escalate_pending_questions(coord, Some(parent_id)).await;
        return false;
    }
    let pending = coord
        .sessions
        .list_collab_pending_questions(Some(parent_id))
        .await;
    for item in pending {
        match try_wake_question_locked(coord, &item, wake_guard).await {
            WakeOutcome::Notified => return true,
            WakeOutcome::Busy => return false,
            WakeOutcome::AlreadyNotified | WakeOutcome::Ended => continue,
        }
    }
    false
}

pub(super) async fn escalate_pending_questions(
    coord: &Arc<TeamCoordinator>,
    parent_id: Option<&str>,
) {
    let pending = coord
        .sessions
        .list_collab_pending_questions(parent_id)
        .await;
    for item in pending {
        coord.remove_notified_question(&item.child_id, &item.request_id);
        escalate_or_retry(coord, &item).await;
    }
}

/// 仅在确认无厂商瞬时探测失败时才上报“未获授权”的待决提问，避免瞬时探测抖动误伤人工。
pub(super) async fn escalate_unauthorized_pending_questions(coord: &Arc<TeamCoordinator>) {
    let Ok((allowed, probe_failed)) = coord.sessions.delegated_models_with_probe_state().await
    else {
        return;
    };
    if probe_failed {
        warn!("派工模型探测存在瞬时失败，暂缓失权待决提问上报人工");
        return;
    }
    let pending = coord.sessions.list_collab_pending_questions(None).await;
    for item in pending {
        let Ok(child) = coord.sessions.get_session(&item.child_id).await else {
            continue;
        };
        let authorized = allowed
            .get(&child.provider)
            .is_some_and(|list| list.iter().any(|m| m.id == child.model));
        if !authorized {
            coord.remove_notified_question(&item.child_id, &item.request_id);
            escalate_or_retry(coord, &item).await;
        }
    }
}

async fn escalate_pending_questions_for_child(coord: &Arc<TeamCoordinator>, child_id: &str) {
    let pending = coord
        .sessions
        .list_collab_pending_questions_for_child(child_id)
        .await;
    for item in pending {
        coord.remove_notified_question(&item.child_id, &item.request_id);
        escalate_or_retry(coord, &item).await;
    }
}

/// 子会话切换厂商/模型后校验新模型是否仍获全局授权；瞬时探测失败时不误判失权提前上报。
pub(super) async fn on_agent_switched(coord: &Arc<TeamCoordinator>, session_id: &str) {
    let Ok(session) = coord.sessions.get_session(session_id).await else {
        coord.clear_notified_for_child(session_id);
        return;
    };
    if session.parent_id.is_none() {
        return;
    }
    if session.archived {
        coord.clear_notified_for_child(session_id);
        return;
    }
    let Ok((allowed, probe_failed)) = coord.sessions.delegated_models_with_probe_state().await
    else {
        return;
    };
    let authorized = allowed
        .get(&session.provider)
        .is_some_and(|list| list.iter().any(|m| m.id == session.model));
    if authorized {
        coord.prune_notified_for_child(session_id).await;
    } else if probe_failed {
        warn!(
            session_id,
            provider = session.provider.as_str(),
            model = %session.model,
            "子会话切模后厂商探测瞬时失败，暂缓将其待决提问误判为未授权上报"
        );
    } else {
        escalate_pending_questions_for_child(coord, session_id).await;
    }
}
