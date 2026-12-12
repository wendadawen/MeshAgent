//! 总控事件循环：全局授权刷新、按真实状态分批合并自动继续、普通提问受限唤醒与及时上报。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use mesh_protocol::{CollabTurnStatus, Event, EventEnvelope, HubScope, Session, SessionStatus};
use tokio::sync::{Mutex, Notify, broadcast};
use tracing::{debug, warn};

use crate::sessions::{PendingCollabTurn, SessionError};
use crate::team::{PendingQuestion, TeamCoordinator};

/// 严格低于 `sessions/collab/wake.rs` 的 `MAX_COLLAB_CONTINUE_PROMPT_CHARS`（16_000），杜绝因截断吞掉未交付轮次。
const SAFE_CONTINUE_PROMPT_CHARS: usize = 15_500;
const TITLE_PREVIEW_CHARS: usize = 32;
const ERROR_PREVIEW_CHARS: usize = 80;

type NotifiedSet = Arc<Mutex<HashSet<String>>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum WakeOutcome {
    Woken,
    Deferred,
    Closed,
}

/// 订阅全局事件流：轻量状态原地维护，重 I/O 异步派发防 `broadcast::Lagged` 漏核心事件。
pub(super) async fn run_event_loop(
    coord: Arc<TeamCoordinator>,
    mut rx: broadcast::Receiver<EventEnvelope>,
    shutdown: Arc<Notify>,
) {
    let notified: NotifiedSet = Arc::new(Mutex::new(HashSet::new()));
    loop {
        let next = tokio::select! {
            _ = shutdown.notified() => break,
            ev = rx.recv() => ev,
        };
        match next {
            Ok(env) => handle_event(&coord, &notified, env).await,
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                warn!(skipped, "总控事件订阅出现滞后，已触发后台对账");
                let (c, n) = (Arc::clone(&coord), Arc::clone(&notified));
                tokio::spawn(async move { reconcile_after_lag(&c, &n).await });
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

async fn handle_event(coord: &Arc<TeamCoordinator>, notified: &NotifiedSet, env: EventEnvelope) {
    if let Event::HubInvalidated {
        scope: HubScope::Settings | HubScope::Providers,
    } = env.event
    {
        let (c, n) = (Arc::clone(coord), Arc::clone(notified));
        tokio::spawn(async move {
            let enabled = c.refresh_delegation().await;
            c.sessions.mark_all_mcp_dirty().await;
            if !enabled {
                escalate_matching_questions(&c, &n, |_| true).await;
            } else {
                try_continue_idle_parents(&c).await;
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
            interrupted,
            ..
        } => {
            let (c, n) = (Arc::clone(coord), Arc::clone(notified));
            tokio::spawn(async move {
                if interrupted {
                    on_turn_interrupted(&c, &n, &sid).await;
                } else {
                    on_turn_finished(&c, &n, &sid, &turn_id).await;
                }
            });
        }
        Event::QuestionRequested { request } if request.awaiting_parent => {
            let (c, n) = (Arc::clone(coord), Arc::clone(notified));
            tokio::spawn(async move {
                on_child_question(&c, &n, &sid, request.id, request.prompt).await;
            });
        }
        Event::QuestionResolved {
            question_id: id, ..
        }
        | Event::RequestEscalated { request_id: id, .. } => {
            clear_question(coord, notified, &id).await;
        }
        Event::SessionUpdated { session } => {
            let (c, n) = (Arc::clone(coord), Arc::clone(notified));
            tokio::spawn(async move { on_session_updated(&c, &n, *session).await });
        }
        _ => {}
    }
}

async fn on_turn_finished(
    coord: &Arc<TeamCoordinator>,
    notified: &NotifiedSet,
    session_id: &str,
    turn_id: &str,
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
    if !try_wake_pending_question_for_parent(coord, notified, session_id).await {
        try_continue_parent(coord, session_id).await;
    }
}

async fn on_turn_interrupted(
    coord: &Arc<TeamCoordinator>,
    notified: &NotifiedSet,
    session_id: &str,
) {
    if coord
        .sessions
        .get_session(session_id)
        .await
        .is_ok_and(|s| s.parent_id.is_none())
    {
        // 停止顶层父会话会暂停自动继续，挂起中的子提问立即转人工，避免干等超时。
        escalate_matching_questions(coord, notified, |q| q.parent_id == session_id).await;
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

async fn try_continue_idle_parents(coord: &Arc<TeamCoordinator>) {
    if !coord.delegation_enabled.load(Ordering::SeqCst) {
        return;
    }
    let Ok(active) = coord.sessions.list_sessions(false, None).await else {
        return;
    };
    for s in active {
        if s.parent_id.is_none() && s.status == SessionStatus::Idle {
            try_continue_parent(coord, &s.id).await;
        }
    }
}

async fn on_session_updated(coord: &Arc<TeamCoordinator>, notified: &NotifiedSet, s: Session) {
    if s.parent_id.is_none() {
        let _ = take_questions(coord, notified, |q| q.child_id == s.id).await;
        if s.archived {
            coord.revoke_session_token(&s.id);
            let _ = take_questions(coord, notified, |q| q.parent_id == s.id).await;
        } else if s.status == SessionStatus::Error {
            escalate_matching_questions(coord, notified, |q| q.parent_id == s.id).await;
        }
    } else if s.archived {
        let _ = take_questions(coord, notified, |q| q.child_id == s.id).await;
    }
}

async fn on_child_question(
    coord: &Arc<TeamCoordinator>,
    notified: &NotifiedSet,
    child_id: &str,
    request_id: String,
    prompt: String,
) {
    let Ok(child) = coord.sessions.get_session(child_id).await else {
        return;
    };
    if child.archived {
        return;
    }
    let Some(parent_id) = child.parent_id.clone() else {
        let _ = coord.sessions.escalate_request(child_id, &request_id).await;
        return;
    };
    let parent_ok = coord.delegation_enabled.load(Ordering::SeqCst)
        && coord
            .sessions
            .get_session(&parent_id)
            .await
            .is_ok_and(|p| !p.archived && p.status != SessionStatus::Error);
    if !parent_ok {
        let _ = coord.sessions.escalate_request(child_id, &request_id).await;
        return;
    }
    if !notified.lock().await.insert(request_id.clone()) {
        return;
    }
    let item = PendingQuestion {
        child_id: child_id.to_owned(),
        parent_id: parent_id.clone(),
        prompt,
    };
    coord
        .pending_questions
        .lock()
        .await
        .insert(request_id.clone(), item.clone());

    let outcome = dispatch_question_wake(coord, notified, &request_id, &item, &child.title).await;
    if outcome == WakeOutcome::Closed {
        return;
    }
    if !coord
        .pending_questions
        .lock()
        .await
        .contains_key(&request_id)
    {
        notified.lock().await.remove(&request_id);
        return;
    }
    spawn_escalation_timer(
        Arc::clone(coord),
        Arc::clone(notified),
        child_id.to_owned(),
        request_id,
    );
    if outcome == WakeOutcome::Deferred
        && coord
            .sessions
            .get_session(&parent_id)
            .await
            .is_ok_and(|p| p.status == SessionStatus::Idle)
    {
        let _ = try_wake_pending_question_for_parent(coord, notified, &parent_id).await;
    }
}

async fn dispatch_question_wake(
    coord: &Arc<TeamCoordinator>,
    notified: &NotifiedSet,
    request_id: &str,
    item: &PendingQuestion,
    child_title: &str,
) -> WakeOutcome {
    let title = compact_inline(child_title, TITLE_PREVIEW_CHARS);
    let wake = format!(
        "[协作提问待处理] 子会话「{title}」（child_id: {}）发起普通提问（request_id: {request_id}）：\n{}\n请调用 `mesh_team_decide_request` 回答（action=\"answer\"）或上报给人处理（action=\"escalate\"）；{} 秒内未处理将自动上报给人。",
        item.child_id,
        item.prompt,
        coord.escalation_timeout.as_secs(),
    );
    match coord
        .sessions
        .try_collab_wake_for_question(&item.parent_id, &item.child_id, request_id, &wake)
        .await
    {
        Ok(true) => WakeOutcome::Woken,
        Ok(false) => {
            clear_question(coord, notified, request_id).await;
            WakeOutcome::Closed
        }
        Err(SessionError::Busy) => {
            notified.lock().await.remove(request_id);
            WakeOutcome::Deferred
        }
        Err(err) => {
            debug!(parent_id = %item.parent_id, "路由子会话提问被拒或失败，立即上报给人: {err}");
            clear_question(coord, notified, request_id).await;
            let _ = coord
                .sessions
                .escalate_request(&item.child_id, request_id)
                .await;
            WakeOutcome::Closed
        }
    }
}

/// 当父会话正常回到空闲时，为尚未唤醒过的待处理子提问提供至多一次受限唤醒；
/// 绝不循环重唤醒同一提问，也不写入 `system_queue` 或 `UserMessage`。
async fn try_wake_pending_question_for_parent(
    coord: &Arc<TeamCoordinator>,
    notified: &NotifiedSet,
    parent_id: &str,
) -> bool {
    let candidates: Vec<(String, PendingQuestion)> = {
        let map = coord.pending_questions.lock().await;
        let done = notified.lock().await;
        map.iter()
            .filter(|(id, q)| q.parent_id == parent_id && !done.contains(id.as_str()))
            .map(|(id, q)| (id.clone(), q.clone()))
            .collect()
    };
    for (req_id, item) in candidates {
        if !coord.delegation_enabled.load(Ordering::SeqCst) {
            escalate_matching_questions(coord, notified, |q| q.parent_id == parent_id).await;
            return false;
        }
        if !notified.lock().await.insert(req_id.clone()) {
            continue;
        }
        let title = coord
            .sessions
            .get_session(&item.child_id)
            .await
            .map(|s| s.title)
            .unwrap_or_default();
        match dispatch_question_wake(coord, notified, &req_id, &item, &title).await {
            WakeOutcome::Woken => return true,
            WakeOutcome::Deferred => return false,
            WakeOutcome::Closed => {}
        }
    }
    false
}

fn spawn_escalation_timer(
    coord: Arc<TeamCoordinator>,
    notified: NotifiedSet,
    child_id: String,
    request_id: String,
) {
    let stop = Arc::clone(&coord.shutdown);
    let timeout = coord.escalation_timeout;
    tokio::spawn(async move {
        tokio::select! {
            _ = stop.notified() => return,
            _ = tokio::time::sleep(timeout) => {}
        }
        let still = coord
            .pending_questions
            .lock()
            .await
            .remove(&request_id)
            .is_some();
        notified.lock().await.remove(&request_id);
        if still {
            let _ = coord
                .sessions
                .escalate_request(&child_id, &request_id)
                .await;
        }
    });
}

async fn clear_question(coord: &Arc<TeamCoordinator>, notified: &NotifiedSet, request_id: &str) {
    coord.pending_questions.lock().await.remove(request_id);
    notified.lock().await.remove(request_id);
}

async fn escalate_matching_questions<F>(
    coord: &Arc<TeamCoordinator>,
    notified: &NotifiedSet,
    pred: F,
) where
    F: FnMut(&PendingQuestion) -> bool,
{
    for (child_id, req_id) in take_questions(coord, notified, pred).await {
        let _ = coord.sessions.escalate_request(&child_id, &req_id).await;
    }
}

async fn take_questions<F>(
    coord: &Arc<TeamCoordinator>,
    notified: &NotifiedSet,
    mut pred: F,
) -> Vec<(String, String)>
where
    F: FnMut(&PendingQuestion) -> bool,
{
    let targets: Vec<(String, String)> = {
        let mut map = coord.pending_questions.lock().await;
        let ids: Vec<String> = map
            .iter()
            .filter(|(_, item)| pred(item))
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| map.remove(&id).map(|item| (item.child_id, id)))
            .collect()
    };
    let mut done = notified.lock().await;
    for (_, req_id) in &targets {
        done.remove(req_id);
    }
    targets
}

/// 事件流滞后补偿对账：刷新授权、防待提问死锁，并为空闲顶层会话补跑未处理的协作自动继续。
async fn reconcile_after_lag(coord: &Arc<TeamCoordinator>, notified: &NotifiedSet) {
    let enabled = coord.refresh_delegation().await;
    if !enabled {
        escalate_matching_questions(coord, notified, |_| true).await;
    }
    let Ok(active) = coord.sessions.list_sessions(false, None).await else {
        return;
    };
    let tracked: HashSet<String> = coord
        .pending_questions
        .lock()
        .await
        .keys()
        .cloned()
        .collect();
    for s in active {
        if s.parent_id.is_some() {
            if s.status == SessionStatus::WaitingApproval
                && let Ok(d) = coord
                    .sessions
                    .get_session_detail(&s.id, None, Some(1))
                    .await
            {
                for req in d.pending_questions {
                    if req.awaiting_parent && (!enabled || !tracked.contains(&req.id)) {
                        let _ = coord.sessions.escalate_request(&s.id, &req.id).await;
                    }
                }
            }
        } else if enabled && s.status == SessionStatus::Idle {
            try_continue_parent(coord, &s.id).await;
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

fn compact_inline(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = flat.chars().take(max_chars).collect();
    if flat.chars().count() > max_chars {
        out.push('…');
    }
    out
}
