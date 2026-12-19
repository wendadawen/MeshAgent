//! 协作事件循环：全局授权刷新、子提问唤醒/超时上报与按真实状态分批合并自动继续。
//!
//! 不再维护任何提问影子表或事件滞后对账；全部待决子提问直接以 `SessionManager::list_collab_pending_questions` 为唯一真源。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use mesh_protocol::{CollabTurnStatus, Event, EventEnvelope, HubScope, Session, SessionStatus};
use tokio::sync::broadcast;
use tracing::{debug, warn};

use crate::sessions::{PendingCollabQuestion, PendingCollabTurn, SessionError};
use crate::team::{TITLE_PREVIEW_CHARS, TeamCoordinator, compact_inline};
use crate::workspace::loopback_mcp::arm_shutdown;

/// 严格低于 `sessions/collab/wake.rs` 的 `MAX_COLLAB_CONTINUE_PROMPT_CHARS`（16_000），杜绝因截断吞掉未交付轮次。
const SAFE_CONTINUE_PROMPT_CHARS: usize = 15_500;
/// 拼入父唤醒提示前对单条子提问正文限长，给标题与末尾 `mesh_team_decide_request` 指令留足预算。
const QUESTION_PROMPT_MAX_CHARS: usize = 8_000;
const ERROR_PREVIEW_CHARS: usize = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeOutcome {
    /// 本次调用已成功唤醒父会话（超时上报定时器已随之挂上）。
    Notified,
    /// 该提问已由并发路径唤醒过（定时器由那条路径负责）。
    AlreadyNotified,
    /// 父会话正忙/有真人排队，暂不起表，待其轮次结束后由续跑路径重试唤醒。
    Busy,
    /// 提问已结束或已立即上报给人。
    Ended,
}

/// 订阅全局事件流：轻量去重维护，重 I/O 异步派发。
pub(super) async fn run_event_loop(
    coord: Arc<TeamCoordinator>,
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
        match next {
            Ok(env) => handle_event(&coord, env).await,
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                warn!(
                    skipped,
                    "协作事件订阅出现滞后，按存储真源补挂待决提问的唤醒/上报"
                );
                let c = Arc::clone(&coord);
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
            if !ok || interrupted {
                coord.clear_notified_for_child(&sid).await;
            }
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
            coord.clear_notified_for_child(&sid).await;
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
    } else if s.archived || s.status == SessionStatus::Error {
        coord.clear_notified_for_child(&s.id).await;
    }
}

/// 事件滞后后以存储真源补挂（single-flight 防重入合并）：
/// 先刷新全局派工授权，裁剪过期提问去重键，补唤醒待决提问，吊销滞后期间已归档父会话残留磁盘令牌，再补扫终态未处理协作轮次。
pub(super) async fn recover_after_lag(coord: &Arc<TeamCoordinator>) {
    coord.lag_recovery_pending.store(true, Ordering::SeqCst);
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
    let _guard = ResetRunning(&coord.lag_recovery_running);
    while coord.lag_recovery_pending.swap(false, Ordering::SeqCst) {
        recover_after_lag_once(coord).await;
    }
}

async fn recover_after_lag_once(coord: &Arc<TeamCoordinator>) {
    let issued_parents = coord.issued_token_parents();
    if !coord.refresh_delegation().await {
        coord.retain_notified_questions(&HashSet::new()).await;
        escalate_pending_questions(coord, None).await;
        return;
    }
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
    coord.retain_notified_questions(&active_keys).await;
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

/// 唤醒父会话成功后才起表：超时仍未处理则上报给人。停机通知在派生前预注册。
fn spawn_escalation_timer(coord: &Arc<TeamCoordinator>, item: &PendingCollabQuestion) {
    let c = Arc::clone(coord);
    let (cid, rid, created_at) = (
        item.child_id.clone(),
        item.request_id.clone(),
        item.created_at,
    );
    let stop = arm_shutdown(&coord.shutdown);
    tokio::spawn(async move {
        tokio::select! {
            _ = stop => (),
            _ = tokio::time::sleep(c.escalation_timeout) => {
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
    let key = (
        item.child_id.clone(),
        item.request_id.clone(),
        item.created_at,
    );
    if !coord.notified_questions.lock().await.insert(key.clone()) {
        return WakeOutcome::AlreadyNotified;
    }
    let wake = format_question_wake_prompt(item, coord.escalation_timeout.as_secs());
    match coord
        .sessions
        .try_collab_wake_for_question(&item.parent_id, &item.child_id, &item.request_id, &wake)
        .await
    {
        Ok(true) => {
            spawn_escalation_timer(coord, item);
            WakeOutcome::Notified
        }
        Err(SessionError::Busy) => {
            coord.notified_questions.lock().await.remove(&key);
            WakeOutcome::Busy
        }
        Ok(false) => {
            coord.notified_questions.lock().await.remove(&key);
            WakeOutcome::Ended
        }
        Err(err) => {
            coord.notified_questions.lock().await.remove(&key);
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
    if !coord.delegation_enabled.load(Ordering::SeqCst) {
        escalate_pending_questions(coord, Some(parent_id)).await;
        return false;
    }
    let pending = coord
        .sessions
        .list_collab_pending_questions(Some(parent_id))
        .await;
    for item in pending {
        match try_wake_question(coord, &item).await {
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
        escalate_pending_questions(coord, Some(session_id)).await;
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

/// 构造子会话提问的父唤醒提示：先对单条 `item.prompt` 保留换行限长，避免末尾工具调用与超时指令被 16k 上限截断。
pub(super) fn format_question_wake_prompt(
    item: &PendingCollabQuestion,
    timeout_secs: u64,
) -> String {
    let title = compact_inline(&item.child_title, TITLE_PREVIEW_CHARS);
    let prompt = truncate_multiline(&item.prompt, QUESTION_PROMPT_MAX_CHARS);
    format!(
        "[协作提问待处理] 子会话「{title}」（child_id: {}）发起普通提问（request_id: {}）：\n{prompt}\n请调用 `mesh_team_decide_request` 回答（action=\"answer\"）或上报给人处理（action=\"escalate\"）；{timeout_secs} 秒内未处理将自动上报给人。",
        item.child_id, item.request_id,
    )
}

fn truncate_multiline(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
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
