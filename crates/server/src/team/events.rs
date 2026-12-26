//! 协作事件循环：全局授权刷新、子提问唤醒/超时上报与按真实状态分批合并自动继续。
//!
//! 不再维护任何提问影子表或事件滞后对账；全部待决子提问直接以 `SessionManager::list_collab_pending_questions` 为唯一真源。

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use mesh_protocol::{CollabTurnStatus, Event, EventEnvelope, HubScope, Session, SessionStatus};
use tokio::sync::{MutexGuard, broadcast};
use tracing::{debug, warn};

use crate::sessions::{PendingCollabQuestion, SessionError};
use crate::team::TeamCoordinator;
use crate::team::prompts::{format_collab_continue_batch, format_question_wake_prompt};
use crate::workspace::loopback_mcp::arm_shutdown;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeOutcome {
    /// 本次调用已成功唤醒父会话（兜底超时上报定时器已按提问去重挂载）。
    Notified,
    /// 该提问已由并发路径唤醒过。
    AlreadyNotified,
    /// 父会话处于运行/待审批回合暂缓唤醒（兜底超时上报定时器已按提问去重挂载）。
    Busy,
    /// 提问已结束或已立即上报给人。
    Ended,
}

/// 订阅全局事件流：持弱引用避免与 `TeamCoordinator` 形成强引用环；轻量去重维护，重 I/O 异步派发。
pub(super) async fn run_event_loop(
    coord: Weak<TeamCoordinator>,
    mut rx: broadcast::Receiver<EventEnvelope>,
    shutdown: impl std::future::Future<Output = ()> + Send,
) {
    // 停机信号由调用方在派生前预注册，循环内复用同一个 future，不再有逐轮重建造成的丢通知窗口。
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        let next = tokio::select! {
            _ = &mut shutdown => break,
            ev = rx.recv() => ev,
        };
        let Some(c) = coord.upgrade() else {
            break;
        };
        match next {
            Ok(env) => handle_event(&c, env).await,
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                warn!(
                    skipped,
                    "协作事件订阅出现滞后，按存储真源补挂待决提问的唤醒/上报"
                );
                let c = Arc::clone(&c);
                tokio::spawn(async move { recover_after_lag(&c).await });
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

async fn handle_event(coord: &Arc<TeamCoordinator>, env: EventEnvelope) {
    if let Event::HubInvalidated {
        scope: HubScope::Settings | HubScope::Providers,
    } = env.event
    {
        let c = Arc::clone(coord);
        tokio::spawn(async move {
            let enabled = c.refresh_delegation().await;
            if !enabled {
                escalate_pending_questions(&c, None).await;
            } else {
                // 部分撤销 `delegated_models` 时，仍需将已失权模型子会话的待决提问及时上报人工。
                escalate_unauthorized_pending_questions(&c).await;
            }
        });
        return;
    }

    let Some(sid) = env.session_id.clone() else {
        return;
    };
    match env.event {
        Event::TurnFinished {
            turn_id,
            ok,
            interrupted,
            ..
        } => {
            let c = Arc::clone(coord);
            tokio::spawn(async move {
                if !ok || interrupted {
                    // 仅清理已失效提问键，避免仍存活的 deferred 异步提问重复唤醒父会话与重挂超时器。
                    c.prune_notified_for_child(&sid).await;
                }
                if interrupted {
                    on_turn_interrupted(&c, &sid).await;
                } else {
                    on_turn_finished(&c, &sid, &turn_id, ok).await;
                }
            });
        }
        Event::QuestionRequested { request } if request.awaiting_parent => {
            let c = Arc::clone(coord);
            tokio::spawn(async move {
                on_child_question(&c, sid, request.id, request.created_at).await;
            });
        }
        Event::QuestionResolved {
            question_id: id, ..
        }
        | Event::RequestEscalated { request_id: id, .. } => {
            coord.remove_notified_question(&sid, &id).await;
        }
        Event::AgentSwitched { .. } => {
            let c = Arc::clone(coord);
            tokio::spawn(async move {
                on_agent_switched(&c, &sid).await;
            });
        }
        Event::SessionUpdated { session } => {
            handle_session_updated(coord, *session).await;
        }
        _ => {}
    }
}

async fn handle_session_updated(coord: &Arc<TeamCoordinator>, s: Session) {
    if s.parent_id.is_none() {
        if s.archived {
            coord.revoke_session_token(&s.id);
        } else if s.status == SessionStatus::Error {
            let c = Arc::clone(coord);
            let pid = s.id;
            tokio::spawn(async move {
                escalate_pending_questions(&c, Some(&pid)).await;
            });
        }
    } else if s.archived {
        coord.clear_notified_for_child(&s.id).await;
    } else if s.status == SessionStatus::Error {
        let c = Arc::clone(coord);
        let cid = s.id;
        tokio::spawn(async move {
            c.prune_notified_for_child(&cid).await;
        });
    }
}

/// 事件滞后后以存储真源补挂（single-flight 防重入合并）：
/// 先刷新全局派工授权，裁剪过期提问去重键，补唤醒待决提问，吊销滞后期间已归档父会话残留磁盘令牌，再补扫终态未处理协作轮次。
pub(super) async fn recover_after_lag(coord: &Arc<TeamCoordinator>) {
    coord.lag_recovery_pending.store(true, Ordering::SeqCst);
    loop {
        if coord
            .lag_recovery_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        struct ResetRunning<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for ResetRunning<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let guard = ResetRunning(&coord.lag_recovery_running);
        while coord.lag_recovery_pending.swap(false, Ordering::SeqCst) {
            recover_after_lag_once(coord).await;
        }
        drop(guard);
        // 释放运行标记后复查 dirty 标志，消除收尾退出与并发滞后写入之间的 lost-wakeup 窗口。
        if !coord.lag_recovery_pending.load(Ordering::SeqCst) {
            return;
        }
    }
}

async fn recover_after_lag_once(coord: &Arc<TeamCoordinator>) {
    let issued_parents = coord.issued_token_parents();
    if !coord.refresh_delegation().await {
        coord.clear_all_question_keys().await;
        escalate_pending_questions(coord, None).await;
        return;
    }
    escalate_unauthorized_pending_questions(coord).await;
    // 查真源前先快照当前已记录的去重键，仅剔除 `prev_keys \ active_keys`，绝不误删查询期间并发新写入的提问。
    let prev_keys = coord.snapshot_question_keys().await;
    let pending = coord.sessions.list_collab_pending_questions(None).await;
    let active_keys: HashSet<_> = pending
        .iter()
        .map(|item| {
            (
                item.child_id.clone(),
                item.request_id.clone(),
                item.created_at,
            )
        })
        .collect();
    coord
        .retain_notified_questions(&prev_keys, &active_keys)
        .await;
    for item in pending {
        try_wake_question(coord, &item).await;
    }
    if let Ok(sessions) = coord.sessions.list_sessions(false, None).await {
        let active_parents: Vec<Session> = sessions
            .into_iter()
            .filter(|s| s.parent_id.is_none())
            .collect();
        let active_ids: HashSet<&str> = active_parents.iter().map(|s| s.id.as_str()).collect();
        for pid in issued_parents {
            if !active_ids.contains(pid.as_str()) {
                let stale = match coord.sessions.get_session(&pid).await {
                    Ok(s) => s.archived || s.parent_id.is_some(),
                    Err(SessionError::NotFound(_)) => true,
                    Err(_) => false,
                };
                if stale {
                    coord.revoke_session_token(&pid);
                }
            }
        }
        for parent in active_parents {
            if parent.status == SessionStatus::Error
                || coord.sessions.is_auto_continue_paused(&parent.id).await
            {
                escalate_pending_questions(coord, Some(&parent.id)).await;
                continue;
            }
            if let Ok(turns) = coord
                .sessions
                .list_collab_turns(&parent.id, None, true)
                .await
                && turns
                    .iter()
                    .any(|t| t.status != mesh_protocol::CollabTurnStatus::Running)
            {
                try_continue_parent(coord, &parent.id).await;
            }
        }
    }
}

async fn on_child_question(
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

/// 按提问键去重挂载一次超时兜底上报定时器（覆盖已唤醒父会话与父忙碌暂缓唤醒两条路径）。
async fn arm_escalation_timer(coord: &Arc<TeamCoordinator>, item: &PendingCollabQuestion) {
    let key = (
        item.child_id.clone(),
        item.request_id.clone(),
        item.created_at,
    );
    if !coord.try_arm_escalation(key.clone()).await {
        return;
    }
    let c = Arc::downgrade(coord);
    let timeout = coord.escalation_timeout;
    let stop = arm_shutdown(&coord.shutdown);
    tokio::spawn(async move {
        tokio::select! {
            _ = stop => (),
            _ = tokio::time::sleep(timeout) => {
                let Some(c) = c.upgrade() else {
                    return;
                };
                c.clear_question_key(&key).await;
                let (cid, rid, created_at) = key;
                let still_live = c
                    .sessions
                    .list_collab_pending_questions(None)
                    .await
                    .into_iter()
                    .any(|q| q.child_id == cid && q.request_id == rid && q.created_at == created_at);
                if still_live {
                    escalate(&c, &cid, &rid).await;
                }
            }
        }
    });
}

/// 将子提问上报给人；失败只记录告警（提问仍留在待决态，可由人工界面处理）。
async fn escalate(coord: &TeamCoordinator, child_id: &str, request_id: &str) {
    if let Err(err) = coord.sessions.escalate_request(child_id, request_id).await {
        warn!(child_id, request_id, "子提问上报给人失败: {err}");
    }
}

async fn try_wake_question(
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

/// 持有同 `parent_id` 串行唤醒锁时执行：先预插入 `notified_questions`，使唤醒期间并发到达的
/// 解决/上报/打断事件能直接摘除该键；非 `Ok(true)` 时回滚；仅当该键仍在集合内时才挂载兜底定时器。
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
        escalate(coord, &item.child_id, &item.request_id).await;
        return WakeOutcome::Ended;
    }
    if !coord.notified_questions.lock().await.insert(key.clone()) {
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
            if coord.notified_questions.lock().await.contains(&key) {
                arm_escalation_timer(coord, item).await;
            }
            WakeOutcome::Notified
        }
        Err(SessionError::Busy) => {
            if coord.notified_questions.lock().await.remove(&key) {
                arm_escalation_timer(coord, item).await;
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
            escalate(coord, &item.child_id, &item.request_id).await;
            WakeOutcome::Ended
        }
    }
}

async fn try_wake_pending_question_for_parent(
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

async fn try_wake_pending_question_for_parent_locked(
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

async fn escalate_pending_questions(coord: &TeamCoordinator, parent_id: Option<&str>) {
    let pending = coord
        .sessions
        .list_collab_pending_questions(parent_id)
        .await;
    for item in pending {
        coord
            .remove_notified_question(&item.child_id, &item.request_id)
            .await;
        escalate(coord, &item.child_id, &item.request_id).await;
    }
}

async fn escalate_unauthorized_pending_questions(coord: &TeamCoordinator) {
    let Ok(allowed) = coord.sessions.delegated_models().await else {
        return;
    };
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
            escalate(coord, &item.child_id, &item.request_id).await;
        }
    }
}

async fn escalate_pending_questions_for_child(coord: &TeamCoordinator, child_id: &str) {
    let pending = coord.sessions.list_collab_pending_questions(None).await;
    for item in pending.into_iter().filter(|q| q.child_id == child_id) {
        coord
            .remove_notified_question(&item.child_id, &item.request_id)
            .await;
        escalate(coord, &item.child_id, &item.request_id).await;
    }
}

/// 子会话切换厂商/模型后校验新模型是否仍获全局授权；失权或归档时立即将待决提问上报人工，防止僵局。
async fn on_agent_switched(coord: &TeamCoordinator, session_id: &str) {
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
    let authorized = coord
        .sessions
        .delegated_models()
        .await
        .ok()
        .is_some_and(|allowed| {
            allowed
                .get(&session.provider)
                .is_some_and(|list| list.iter().any(|m| m.id == session.model))
        });
    if !authorized {
        escalate_pending_questions_for_child(coord, session_id).await;
    } else {
        coord.prune_notified_for_child(session_id).await;
    }
}

pub(super) async fn on_turn_finished(
    coord: &Arc<TeamCoordinator>,
    session_id: &str,
    turn_id: &str,
    ok: bool,
) {
    let Ok(session) = coord.sessions.get_session(session_id).await else {
        return;
    };
    if session.archived {
        return;
    }
    if let Some(parent_id) = session.parent_id.as_deref() {
        // 仅当本轮是真实未处理的父派发终态协作轮次（Done/Error）时才尝试继续父会话；用户直聊绝不触发。
        let Ok(unhandled) = coord
            .sessions
            .list_collab_turns(parent_id, Some(session_id), true)
            .await
        else {
            return;
        };
        let is_pending_collab = unhandled.iter().any(|t| {
            t.turn_id == turn_id
                && t.handled_at.is_none()
                && matches!(t.status, CollabTurnStatus::Done | CollabTurnStatus::Error)
        });
        if is_pending_collab {
            try_continue_parent(coord, parent_id).await;
        }
        return;
    }
    if !ok {
        // 顶层父会话轮次失败时绝不唤醒父会话，直接将其下属待处理提问上报给人。
        escalate_pending_questions(coord, Some(session_id)).await;
        return;
    }
    try_continue_parent(coord, session_id).await;
}

async fn on_turn_interrupted(coord: &Arc<TeamCoordinator>, session_id: &str) {
    if coord
        .sessions
        .get_session(session_id)
        .await
        .is_ok_and(|s| s.parent_id.is_none())
    {
        // 停止顶层父会话会暂停自动继续，挂起中的子提问立即转人工，避免干等超时。
        escalate_pending_questions(coord, Some(session_id)).await;
    }
}

async fn try_continue_parent(coord: &Arc<TeamCoordinator>, parent_id: &str) {
    if !coord.delegation_enabled.load(Ordering::SeqCst)
        || coord.sessions.is_auto_continue_paused(parent_id).await
    {
        escalate_pending_questions(coord, Some(parent_id)).await;
        return;
    }
    let lock = coord.parent_wake_locks.get_or_create(parent_id);
    {
        let guard = lock.lock().await;
        // 同父会话锁内优先唤醒待决子提问，彻底杜绝并发 `try_continue_parent` 抢跑导致子提问干等超时。
        if !try_wake_pending_question_for_parent_locked(coord, parent_id, &guard).await
            && coord.delegation_enabled.load(Ordering::SeqCst)
            && let Err(err) = coord
                .sessions
                .try_collab_continue_batch(parent_id, format_collab_continue_batch)
                .await
        {
            debug!(parent_id, "协作自动继续跳过或失败: {err}");
        }
    }
    drop(lock);
    coord.parent_wake_locks.prune(parent_id);
}
