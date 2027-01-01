//! 协作事件循环：全局授权刷新、事件分发、滞后补扫与终态自动继续。
//!
//! 不再维护任何提问影子表或事件滞后对账；全部待决子提问直接以 `SessionManager::list_collab_pending_questions` 为唯一真源。

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use mesh_protocol::{CollabTurnStatus, Event, EventEnvelope, HubScope, Session, SessionStatus};
use tokio::sync::broadcast;
use tracing::{debug, warn};

use crate::sessions::SessionError;
use crate::team::TeamCoordinator;
use crate::team::events_wake::{
    escalate_pending_questions, escalate_unauthorized_pending_questions, on_agent_switched,
    on_child_question, try_wake_pending_question_for_parent_locked, try_wake_question,
};
use crate::team::prompts::format_collab_continue_batch;

/// 订阅全局事件流：持弱引用避免与 `TeamCoordinator` 形成强引用环；轻量去重维护，重 I/O 异步派发。
pub(super) async fn run_event_loop(
    coord: Weak<TeamCoordinator>,
    mut rx: broadcast::Receiver<EventEnvelope>,
    shutdown: impl std::future::Future<Output = ()> + Send,
) {
    let mut last_seq = 0;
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
            Ok(env) => {
                last_seq = last_seq.max(env.seq);
                handle_event(&c, env).await;
            }
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                warn!(
                    skipped,
                    "协作事件订阅出现滞后，按存储真源补挂待决提问的唤醒/上报"
                );
                let c = Arc::clone(&c);
                tokio::spawn(async move { recover_after_lag(&c, last_seq).await });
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
            coord.remove_notified_question(&sid, &id);
        }
        Event::AgentSwitched { .. } => {
            let c = Arc::clone(coord);
            tokio::spawn(async move {
                on_agent_switched(&c, &sid).await;
            });
        }
        Event::SessionUpdated { session } => {
            handle_session_updated(coord, *session);
        }
        _ => {}
    }
}

fn handle_session_updated(coord: &Arc<TeamCoordinator>, s: Session) {
    if s.parent_id.is_none() {
        if s.archived {
            coord.revoke_session_token(&s.id);
        } else {
            coord.allow_session_token(&s.id);
            if s.status == SessionStatus::Error {
                let c = Arc::clone(coord);
                let pid = s.id;
                tokio::spawn(async move {
                    if c.sessions.has_child_sessions(&pid).await {
                        escalate_pending_questions(&c, Some(&pid)).await;
                    }
                });
            }
        }
    } else if s.archived {
        coord.clear_notified_for_child(&s.id);
    } else if s.status == SessionStatus::Error {
        let c = Arc::clone(coord);
        let cid = s.id;
        tokio::spawn(async move {
            c.prune_notified_for_child(&cid).await;
        });
    }
}

/// 事件滞后后以存储真源补挂（single-flight 防重入合并）。
pub(super) async fn recover_after_lag(coord: &Arc<TeamCoordinator>, since: u64) {
    coord
        .lag_recovery_pending
        .fetch_min(since, Ordering::SeqCst);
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
        loop {
            let after = coord.lag_recovery_pending.swap(u64::MAX, Ordering::SeqCst);
            if after == u64::MAX {
                break;
            }
            recover_after_lag_once(coord, after).await;
        }
        drop(guard);
        if coord.lag_recovery_pending.load(Ordering::SeqCst) == u64::MAX {
            return;
        }
    }
}

async fn recover_after_lag_once(coord: &Arc<TeamCoordinator>, after: u64) {
    let issued_parents = coord.issued_token_parents();
    if coord.is_stopping() {
        return;
    }
    let pending = coord.sessions.list_collab_pending_questions(None).await;
    for item in &pending {
        coord.track_question(&(
            item.child_id.clone(),
            item.request_id.clone(),
            item.created_at,
        ));
    }
    if !coord.refresh_delegation().await {
        coord.clear_all_question_keys();
        escalate_pending_questions(coord, None).await;
        return;
    }
    escalate_unauthorized_pending_questions(coord).await;
    // 查真源前先快照当前已记录的去重键，仅剔除 `prev_keys \ active_keys`，绝不误删并发新写入的提问。
    let prev_keys = coord.snapshot_question_keys();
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
    coord.retain_notified_questions(&prev_keys, &active_keys);
    for item in pending {
        try_wake_question(coord, &item).await;
    }
    let candidates = coord
        .sessions
        .pending_collab_parents(after)
        .await
        .unwrap_or_default();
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
            // 广播滞后期间漏掉取消归档事件时，同步恢复活跃顶层会话的令牌签发资格。
            coord.allow_session_token(&parent.id);
            if !coord.sessions.has_child_sessions(&parent.id).await {
                continue;
            }
            if parent.status == SessionStatus::Error
                || coord.sessions.is_auto_continue_paused(&parent.id).await
            {
                escalate_pending_questions(coord, Some(&parent.id)).await;
                continue;
            }
            if candidates.contains(&parent.id) && !coord.is_stopping() {
                try_continue_parent(coord, &parent.id).await;
            }
        }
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
        && coord.sessions.has_child_sessions(session_id).await
    {
        escalate_pending_questions(coord, Some(session_id)).await;
    }
}

async fn try_continue_parent(coord: &Arc<TeamCoordinator>, parent_id: &str) {
    // 从未派过子会话的普通主会话直接短路，免去每轮结束的多表查询与锁争用。
    if !coord.sessions.has_child_sessions(parent_id).await {
        return;
    }
    if !coord.delegation_enabled.load(Ordering::SeqCst)
        || coord.sessions.is_auto_continue_paused(parent_id).await
    {
        escalate_pending_questions(coord, Some(parent_id)).await;
        return;
    }
    let lock = coord.parent_wake_locks.get_or_create(parent_id);
    {
        let guard = lock.lock().await;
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
