//! 协作子提问唤醒、兜底超时上报重试与模型授权失权上报。

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use mesh_protocol::SessionStatus;
use tokio::sync::MutexGuard;
use tokio::task::AbortHandle;
use tracing::{debug, warn};

use crate::sessions::{PendingCollabQuestion, SessionError};
use crate::team::prompts::format_question_wake_prompt;
use crate::team::{QuestionKey, TeamCoordinator};
use crate::workspace::loopback_mcp::arm_shutdown;

const MAX_ESCALATION_RETRIES: u32 = 5;
const MAX_ESCALATION_RETRY_BACKOFF: Duration = Duration::from_secs(30);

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

fn escalation_retry_delay(base: Duration, attempt: u32) -> Duration {
    base.min(MAX_ESCALATION_RETRY_BACKOFF)
        .saturating_mul(attempt.min(4))
        .min(MAX_ESCALATION_RETRY_BACKOFF)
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
        escalate(coord, &child_id, &request_id).await;
        return;
    };
    let Some(question) = coord
        .sessions
        .list_collab_pending_questions(Some(&parent_id))
        .await
        .into_iter()
        .find(|q| {
            q.child_id == child_id && q.request_id == request_id && q.created_at == created_at
        })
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

async fn is_question_active(coord: &TeamCoordinator, item: &PendingCollabQuestion) -> bool {
    coord
        .sessions
        .list_collab_pending_questions(Some(&item.parent_id))
        .await
        .into_iter()
        .any(|q| {
            q.child_id == item.child_id
                && q.request_id == item.request_id
                && q.created_at == item.created_at
        })
}

fn spawn_escalation_task(
    coord: &Arc<TeamCoordinator>,
    key: QuestionKey,
    token: u64,
    delay: Duration,
    attempt: u32,
) -> AbortHandle {
    let c = Arc::downgrade(coord);
    let base_timeout = coord.escalation_timeout;
    let stop = arm_shutdown(&coord.shutdown);
    tokio::spawn(async move {
        tokio::select! {
            _ = stop => (),
            _ = tokio::time::sleep(delay) => {
                let Some(c) = c.upgrade() else {
                    return;
                };
                if c.is_stopping() {
                    c.finish_escalation_timer(&key, token).await;
                    return;
                }
                if !c.is_escalation_token_current(&key, token).await {
                    return;
                }
                let (cid, rid, created_at) = key.clone();
                let still_live = c
                    .sessions
                    .list_collab_pending_questions(None)
                    .await
                    .into_iter()
                    .any(|q| {
                        q.child_id == cid && q.request_id == rid && q.created_at == created_at
                    });
                if c.is_stopping() {
                    c.finish_escalation_timer(&key, token).await;
                    return;
                }
                if !still_live || escalate(&c, &cid, &rid).await {
                    c.finish_escalation_and_remove_notified(&key, token).await;
                    return;
                }
                // 瞬时上报失败：保留去重键并按有界退避重挂新一代定时器自愈，绝不静默丢弃。
                if attempt < MAX_ESCALATION_RETRIES
                    && !c.is_stopping()
                    && let Some(next_token) = c.rotate_escalation_token(&key, token).await
                {
                    let next_delay = escalation_retry_delay(base_timeout, attempt + 1);
                    let handle =
                        spawn_escalation_task(&c, key.clone(), next_token, next_delay, attempt + 1);
                    c.attach_escalation_handle(&key, next_token, handle).await;
                    return;
                }
                warn!(
                    child_id = %cid,
                    request_id = %rid,
                    attempts = attempt + 1,
                    "子提问兜底上报已达重试上限或协调器停机，回收去重键"
                );
                c.finish_escalation_and_remove_notified(&key, token).await;
            }
        }
    })
    .abort_handle()
}

/// 按提问键去重挂载一次超时兜底上报定时器（停机态立即跳过，防止挂满 90s）。
async fn arm_escalation_timer(coord: &Arc<TeamCoordinator>, item: &PendingCollabQuestion) {
    if coord.is_stopping() {
        return;
    }
    let key = (
        item.child_id.clone(),
        item.request_id.clone(),
        item.created_at,
    );
    let Some(token) = coord.try_reserve_escalation(key.clone()).await else {
        return;
    };
    let handle = spawn_escalation_task(coord, key.clone(), token, coord.escalation_timeout, 0);
    coord.attach_escalation_handle(&key, token, handle).await;
}

#[cfg(test)]
pub(super) async fn arm_escalation_timer_for_test(
    coord: &Arc<TeamCoordinator>,
    item: &PendingCollabQuestion,
) {
    arm_escalation_timer(coord, item).await;
}

/// 立即尝试上报人工；若失败且协调器未停机、提问仍活跃，则挂载退避重试定时器，绝不丢成无人看管。
async fn escalate_or_retry(coord: &Arc<TeamCoordinator>, item: &PendingCollabQuestion) -> bool {
    if coord.is_stopping() {
        return false;
    }
    if escalate(coord, &item.child_id, &item.request_id).await {
        return true;
    }
    if !coord.is_stopping() && is_question_active(coord, item).await {
        let key = (
            item.child_id.clone(),
            item.request_id.clone(),
            item.created_at,
        );
        if let Some(token) = coord.try_reserve_escalation(key.clone()).await {
            let delay = escalation_retry_delay(coord.escalation_timeout, 1);
            let handle = spawn_escalation_task(coord, key.clone(), token, delay, 1);
            coord.attach_escalation_handle(&key, token, handle).await;
        }
    }
    false
}

/// 将子提问上报给人；失败返回 `false` 并保留待决/去重态由退避定时器重试。
pub(super) async fn escalate(coord: &TeamCoordinator, child_id: &str, request_id: &str) -> bool {
    if coord.is_stopping() {
        return false;
    }
    #[cfg(test)]
    {
        let mut q = coord.questions.lock().await;
        if q.fail_escalate_remaining > 0 {
            q.fail_escalate_remaining -= 1;
            return false;
        }
    }
    match coord.sessions.escalate_request(child_id, request_id).await {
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
    let lock = coord.parent_wake_locks.get_or_create(&item.parent_id);
    let outcome = {
        let guard = lock.lock().await;
        try_wake_question_locked(coord, item, &guard).await
    };
    drop(lock);
    coord.parent_wake_locks.prune(&item.parent_id);
    outcome
}

/// 持有同 `parent_id` 串行唤醒锁时执行：单锁预插入去重键，唤醒返回后先复核停机态与提问活跃性，
/// 再于单锁内原子确认/回滚并预留兜底定时器令牌，彻底消除孤儿定时器与停机后挂满超时。
async fn try_wake_question_locked(
    coord: &Arc<TeamCoordinator>,
    item: &PendingCollabQuestion,
    _wake_guard: &MutexGuard<'_, ()>,
) -> WakeOutcome {
    let key = (
        item.child_id.clone(),
        item.request_id.clone(),
        item.created_at,
    );
    if !coord.delegation_enabled.load(Ordering::SeqCst) {
        coord.clear_question_key(&key).await;
        escalate_or_retry(coord, item).await;
        return WakeOutcome::Ended;
    }
    if !coord.begin_question_wake(key.clone()).await {
        arm_escalation_timer(coord, item).await;
        return WakeOutcome::AlreadyNotified;
    }
    let wake = format_question_wake_prompt(item, coord.escalation_timeout.as_secs());
    match coord
        .sessions
        .try_collab_wake_for_question(&item.parent_id, &item.child_id, &item.request_id, &wake)
        .await
    {
        Ok(true) => {
            if !coord.is_stopping()
                && is_question_active(coord, item).await
                && let Some(token) = coord.confirm_wake_and_reserve(&key).await
            {
                let handle =
                    spawn_escalation_task(coord, key.clone(), token, coord.escalation_timeout, 0);
                coord.attach_escalation_handle(&key, token, handle).await;
            }
            WakeOutcome::Notified
        }
        Err(SessionError::Busy) => {
            let should_arm = !coord.is_stopping() && is_question_active(coord, item).await;
            if let Some(token) = coord
                .rollback_wake_and_maybe_reserve(&key, should_arm)
                .await
            {
                let handle =
                    spawn_escalation_task(coord, key.clone(), token, coord.escalation_timeout, 0);
                coord.attach_escalation_handle(&key, token, handle).await;
            }
            WakeOutcome::Busy
        }
        Ok(false) => {
            coord.clear_question_key(&key).await;
            WakeOutcome::Ended
        }
        Err(err) => {
            coord.clear_question_key(&key).await;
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
        coord
            .remove_notified_question(&item.child_id, &item.request_id)
            .await;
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
            coord
                .remove_notified_question(&item.child_id, &item.request_id)
                .await;
            escalate_or_retry(coord, &item).await;
        }
    }
}

async fn escalate_pending_questions_for_child(coord: &Arc<TeamCoordinator>, child_id: &str) {
    let pending = coord.sessions.list_collab_pending_questions(None).await;
    for item in pending.into_iter().filter(|q| q.child_id == child_id) {
        coord
            .remove_notified_question(&item.child_id, &item.request_id)
            .await;
        escalate_or_retry(coord, &item).await;
    }
}

/// 子会话切换厂商/模型后校验新模型是否仍获全局授权；瞬时探测失败时不误判失权提前上报。
pub(super) async fn on_agent_switched(coord: &Arc<TeamCoordinator>, session_id: &str) {
    let Ok(session) = coord.sessions.get_session(session_id).await else {
        coord.clear_notified_for_child(session_id).await;
        return;
    };
    if session.parent_id.is_none() {
        return;
    }
    if session.archived {
        coord.clear_notified_for_child(session_id).await;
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
