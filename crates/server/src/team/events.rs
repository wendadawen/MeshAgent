//! 总控事件循环：全局授权刷新、按真实状态分批合并自动继续与滞后对账。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use mesh_protocol::{CollabTurnStatus, Event, EventEnvelope, HubScope, Session, SessionStatus};
use tokio::sync::{Notify, broadcast};
use tracing::{debug, warn};

use crate::sessions::{PendingCollabTurn, SessionError};
use crate::team::questions::{
    escalate_matching_questions, on_child_question, try_wake_pending_question_for_parent,
};
use crate::team::{TITLE_PREVIEW_CHARS, TeamCoordinator, compact_inline};

/// 严格低于 `sessions/collab/wake.rs` 的 `MAX_COLLAB_CONTINUE_PROMPT_CHARS`（16_000），杜绝因截断吞掉未交付轮次。
const SAFE_CONTINUE_PROMPT_CHARS: usize = 15_500;
const ERROR_PREVIEW_CHARS: usize = 80;
/// 滞后发生后先非阻塞消费缓冲尾部事件的有界上限，避免对账抢先误杀尚未读出的新提问。
const MAX_LAG_DRAIN: usize = 4096;

/// 订阅全局事件流：轻量状态原地维护，重 I/O 异步派发防 `broadcast::Lagged` 漏核心事件。
pub(super) async fn run_event_loop(
    coord: Arc<TeamCoordinator>,
    mut rx: broadcast::Receiver<EventEnvelope>,
    shutdown: Arc<Notify>,
) {
    loop {
        let next = tokio::select! {
            _ = shutdown.notified() => break,
            ev = rx.recv() => ev,
        };
        match next {
            Ok(env) => handle_event(&coord, env).await,
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                warn!(skipped, "总控事件订阅出现滞后，已触发后台对账");
                if !drain_buffered_after_lag(&coord, &mut rx).await {
                    break;
                }
                schedule_reconcile(&coord);
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

/// 在滞后对账启动前先消费通道中已就绪的尾部事件，确保新到达或已终结的提问先同步落账。
async fn drain_buffered_after_lag(
    coord: &Arc<TeamCoordinator>,
    rx: &mut broadcast::Receiver<EventEnvelope>,
) -> bool {
    for _ in 0..MAX_LAG_DRAIN {
        match rx.try_recv() {
            Ok(env) => handle_event(coord, env).await,
            Err(broadcast::error::TryRecvError::Lagged(more)) => {
                warn!(skipped = more, "总控事件补消费期间继续滞后，合并后续对账");
            }
            Err(broadcast::error::TryRecvError::Empty) => return true,
            Err(broadcast::error::TryRecvError::Closed) => return false,
        }
    }
    true
}

fn schedule_reconcile(coord: &Arc<TeamCoordinator>) {
    if coord.reconcile_pending.swap(true, Ordering::SeqCst) {
        return;
    }
    let c = Arc::clone(coord);
    tokio::spawn(async move {
        let _guard = c.reconcile_lock.lock().await;
        while c.reconcile_pending.swap(false, Ordering::SeqCst) {
            reconcile_after_lag(&c).await;
        }
    });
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
                escalate_matching_questions(&c, |_| true).await;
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
            // 与会话层 `finish_turn_state` 对齐：打断/失败清全部子提问，正常完成仅保留 `deferred` 提问。
            coord
                .questions
                .lock()
                .await
                .clear_for_child(&sid, ok && !interrupted);
            let c = Arc::clone(coord);
            tokio::spawn(async move {
                if interrupted {
                    on_turn_interrupted(&c, &sid).await;
                } else {
                    on_turn_finished(&c, &sid, &turn_id, ok).await;
                }
            });
        }
        Event::QuestionRequested { request } if request.awaiting_parent => {
            let prompt = request.summary();
            let epoch = coord.questions.lock().await.register_incoming(
                &sid,
                &request.id,
                &prompt,
                request.deferred,
            );
            if let Some(epoch) = epoch {
                let c = Arc::clone(coord);
                tokio::spawn(async move {
                    on_child_question(&c, sid, epoch).await;
                });
            }
        }
        Event::QuestionResolved {
            question_id: id, ..
        }
        | Event::RequestEscalated { request_id: id, .. } => {
            coord.questions.lock().await.resolve(&sid, &id);
        }
        Event::AgentSwitched { .. } => {
            coord.questions.lock().await.clear_for_child(&sid, false);
        }
        Event::SessionUpdated { session } => {
            handle_session_updated(coord, *session).await;
        }
        _ => {}
    }
}

async fn handle_session_updated(coord: &Arc<TeamCoordinator>, s: Session) {
    if s.parent_id.is_none() {
        {
            let mut book = coord.questions.lock().await;
            book.clear_for_child(&s.id, false);
            if s.archived {
                let _ = book.take_matching(|q| q.parent_id.as_deref() == Some(s.id.as_str()));
            }
        }
        if s.archived {
            coord.revoke_session_token(&s.id);
        } else if s.status == SessionStatus::Error {
            let c = Arc::clone(coord);
            let pid = s.id;
            tokio::spawn(async move {
                escalate_matching_questions(&c, |q| q.parent_id.as_deref() == Some(pid.as_str()))
                    .await;
            });
        }
    } else if s.archived || s.status == SessionStatus::Error {
        coord.questions.lock().await.clear_for_child(&s.id, false);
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
        escalate_matching_questions(coord, |q| q.parent_id.as_deref() == Some(session_id)).await;
        return;
    }
    if !try_wake_pending_question_for_parent(coord, session_id).await {
        try_continue_parent(coord, session_id).await;
    }
}

async fn on_turn_interrupted(coord: &Arc<TeamCoordinator>, session_id: &str) {
    if coord
        .sessions
        .get_session(session_id)
        .await
        .is_ok_and(|s| s.parent_id.is_none())
    {
        // 停止顶层父会话会暂停自动继续，挂起中的子提问立即转人工，避免干等超时。
        escalate_matching_questions(coord, |q| q.parent_id.as_deref() == Some(session_id)).await;
    }
}

async fn try_continue_parent(coord: &Arc<TeamCoordinator>, parent_id: &str) {
    if !coord.delegation_enabled.load(Ordering::SeqCst) {
        return;
    }
    if let Err(err) = coord
        .sessions
        .try_collab_continue_batch(parent_id, format_collab_continue_batch)
        .await
    {
        debug!(parent_id, "协作自动继续跳过或失败: {err}");
    }
}

/// 事件流滞后补偿对账：刷新授权、全量核对并裁剪失效提问、防待提问死锁，再为空闲父会话有序补唤醒。
async fn reconcile_after_lag(coord: &Arc<TeamCoordinator>) {
    let enabled = coord.refresh_delegation().await;
    if !enabled {
        escalate_matching_questions(coord, |_| true).await;
    }
    let cutoff_epoch = coord.questions.lock().await.current_epoch();
    let Ok(active) = coord.sessions.list_sessions(false, None).await else {
        return;
    };
    let mut active_parents: HashMap<String, SessionStatus> = HashMap::new();
    let mut active_children: Vec<Session> = Vec::new();
    for s in active {
        if s.parent_id.is_none() {
            active_parents.insert(s.id, s.status);
        } else {
            active_children.push(s);
        }
    }
    for pid in coord.token_parent_ids() {
        if !active_parents.contains_key(&pid)
            && matches!(
                coord.sessions.get_session(&pid).await,
                Err(SessionError::NotFound(_)) | Ok(Session { archived: true, .. })
            )
        {
            coord.revoke_session_token(&pid);
        }
    }

    let mut live_awaiting = HashSet::new();
    let mut paused = HashMap::new();
    for child in active_children {
        let Some(parent_id) = child.parent_id else {
            continue;
        };
        let ids = coord
            .sessions
            .pending_child_question_ids(&parent_id, &child.id)
            .await;
        if ids.is_empty() {
            continue;
        }
        let is_paused = match paused.get(&parent_id) {
            Some(&value) => value,
            None => {
                let value = coord
                    .sessions
                    .collab_auto_continue_paused(&parent_id)
                    .await
                    .unwrap_or(true);
                paused.insert(parent_id.clone(), value);
                value
            }
        };
        let parent_active = enabled
            && !is_paused
            && active_parents
                .get(&parent_id)
                .is_some_and(|s| *s != SessionStatus::Error);
        for id in ids {
            let known = coord.questions.lock().await.find(&child.id, &id);
            if let Some(epoch) = known {
                if parent_active || epoch >= cutoff_epoch {
                    live_awaiting.insert(epoch);
                    continue;
                }
                coord.questions.lock().await.remove(epoch);
            }
            let _ = coord.sessions.escalate_request(&child.id, &id).await;
        }
    }
    coord
        .questions
        .lock()
        .await
        .prune_before(cutoff_epoch, &live_awaiting);

    if enabled {
        for (parent_id, status) in active_parents {
            if status == SessionStatus::Idle
                && !try_wake_pending_question_for_parent(coord, &parent_id).await
            {
                try_continue_parent(coord, &parent_id).await;
            }
        }
    }
}

/// 生成单次合并协作续跑提示词及实际交付的明确 `turn_id` 列表；
/// 任何因长度受限暂未列入本批的轮次绝不放进回执列表，保持未处理等待后续投递。
pub(super) fn format_collab_continue_batch(pending: &[PendingCollabTurn]) -> (String, Vec<String>) {
    if pending.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut seen = HashSet::with_capacity(pending.len());
    let unique: Vec<&PendingCollabTurn> = pending
        .iter()
        .filter(|item| seen.insert(item.turn.turn_id.as_str()))
        .collect();
    let detailed = render_detailed(&unique);
    if detailed.chars().count() <= SAFE_CONTINUE_PROMPT_CHARS {
        let ids = unique.iter().map(|i| i.turn.turn_id.clone()).collect();
        return (detailed, ids);
    }
    render_grouped_batch(&unique, SAFE_CONTINUE_PROMPT_CHARS)
}

fn render_detailed(items: &[&PendingCollabTurn]) -> String {
    let mut out = format!(
        "[协作结果待处理] 共有 {} 轮未处理的协作已完成。请调用 `mesh_team_read_child(child_id, turn_id)` 读取对应轮次结果（如需总览可调 `mesh_team_list_children`）：\n",
        items.len()
    );
    for item in items {
        let title = compact_inline(&item.child_title, TITLE_PREVIEW_CHARS);
        let status = if item.turn.status == CollabTurnStatus::Error {
            "失败"
        } else {
            "完成"
        };
        out.push_str(&format!(
            "- child_id={} 标题「{}」 第{}轮 turn_id={} 状态={}",
            item.turn.child_id, title, item.turn.round, item.turn.turn_id, status
        ));
        if item.turn.status == CollabTurnStatus::Error
            && let Some(err) = item.turn.error.as_deref()
        {
            let short = compact_inline(err, ERROR_PREVIEW_CHARS);
            if !short.is_empty() {
                out.push_str(&format!(" 错误={short}"));
            }
        }
        out.push('\n');
    }
    out
}

fn render_grouped_batch(items: &[&PendingCollabTurn], max_chars: usize) -> (String, Vec<String>) {
    let mut order: Vec<&str> = Vec::new();
    let mut by_child: HashMap<&str, Vec<&PendingCollabTurn>> = HashMap::new();
    for &item in items {
        let cid = item.turn.child_id.as_str();
        if !by_child.contains_key(cid) {
            order.push(cid);
        }
        by_child.entry(cid).or_default().push(item);
    }
    let (total_children, total_turns) = (order.len(), items.len());
    let overhead = batch_header(total_children, total_turns, total_turns.saturating_sub(1))
        .chars()
        .count()
        + batch_footer(total_turns).chars().count()
        + 1;
    let body_budget = max_chars.saturating_sub(overhead);

    let (mut body, mut body_chars, mut delivered) = (String::new(), 0usize, Vec::new());
    'outer: for cid in &order {
        let Some(turns) = by_child.get(cid) else {
            continue;
        };
        let (prefix, suffix) = (format!("- child_id={cid} rounds=["), "]\n");
        let mut parts = Vec::new();
        let mut line_chars = prefix.chars().count() + suffix.chars().count();
        for item in turns {
            let tag = if item.turn.status == CollabTurnStatus::Error {
                "err"
            } else {
                "ok"
            };
            let part = format!("r{}:{}({})", item.turn.round, item.turn.turn_id, tag);
            let add = part.chars().count() + usize::from(!parts.is_empty());
            if body_chars + line_chars + add > body_budget {
                if !parts.is_empty() {
                    body.push_str(&format!("{prefix}{}{suffix}", parts.join(",")));
                }
                break 'outer;
            }
            parts.push(part);
            line_chars += add;
            delivered.push(item.turn.turn_id.clone());
        }
        if !parts.is_empty() {
            body.push_str(&format!("{prefix}{}{suffix}", parts.join(",")));
            body_chars += line_chars;
        }
    }
    if delivered.is_empty() {
        return (String::new(), Vec::new());
    }
    let rem = total_turns.saturating_sub(delivered.len());
    let header = batch_header(total_children, total_turns, delivered.len());
    (format!("{header}{body}{}", batch_footer(rem)), delivered)
}

fn batch_header(total_children: usize, total_turns: usize, delivered_turns: usize) -> String {
    if delivered_turns >= total_turns {
        format!(
            "[协作结果待处理] 共 {total_children} 项子会话、{total_turns} 轮未处理已完成。请调用 `mesh_team_read_child(child_id, turn_id)` 获取各轮结果：\n"
        )
    } else {
        format!(
            "[协作结果待处理] 共 {total_children} 项子会话、{total_turns} 轮未处理已完成；受长度限制本次先交付 {delivered_turns} 轮，请调用 `mesh_team_read_child(child_id, turn_id)` 获取以下各轮结果：\n"
        )
    }
}

fn batch_footer(remaining_turns: usize) -> String {
    if remaining_turns == 0 {
        String::new()
    } else {
        format!(
            "- 其余 {remaining_turns} 轮仍保持未处理，待本轮完成后继续投递（也可先调 `mesh_team_list_children` 查看）。\n"
        )
    }
}
