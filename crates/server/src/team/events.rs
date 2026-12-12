//! 总控事件循环：全局授权刷新、按真实状态合并自动继续、普通提问路由与超时上报。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use mesh_protocol::{CollabTurnStatus, Event, EventEnvelope, HubScope, Session, SessionStatus};
use tokio::sync::{Notify, broadcast};
use tracing::{debug, warn};

use crate::sessions::PendingCollabTurn;
use crate::team::{PendingQuestion, TeamCoordinator};

/// 严格低于 `sessions/collab.rs` 的 `MAX_COLLAB_CONTINUE_PROMPT_CHARS`（16_000），杜绝因截断吞掉有效任务。
const SAFE_CONTINUE_PROMPT_CHARS: usize = 15_500;
const TITLE_PREVIEW_CHARS: usize = 32;
const ERROR_PREVIEW_CHARS: usize = 80;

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
                let c = Arc::clone(&coord);
                tokio::spawn(async move {
                    reconcile_after_lag(&c).await;
                });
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
            c.refresh_delegation().await;
            c.sessions.mark_all_mcp_dirty().await;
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
        } if !interrupted => {
            let c = Arc::clone(coord);
            tokio::spawn(async move {
                on_turn_finished(&c, &sid, &turn_id).await;
            });
        }
        Event::QuestionRequested { request } if request.awaiting_parent => {
            let c = Arc::clone(coord);
            tokio::spawn(async move {
                on_child_question(&c, &sid, request.id, request.prompt).await;
            });
        }
        Event::QuestionResolved { question_id, .. } => {
            coord.pending_questions.lock().await.remove(&question_id);
        }
        Event::RequestEscalated { request_id, .. } => {
            coord.pending_questions.lock().await.remove(&request_id);
        }
        Event::SessionUpdated { session } => {
            let c = Arc::clone(coord);
            tokio::spawn(async move {
                on_session_updated(&c, *session).await;
            });
        }
        _ => {}
    }
}

async fn on_turn_finished(coord: &Arc<TeamCoordinator>, session_id: &str, turn_id: &str) {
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
    try_continue_parent(coord, session_id).await;
}

async fn try_continue_parent(coord: &Arc<TeamCoordinator>, parent_id: &str) {
    if let Err(err) = coord
        .sessions
        .try_collab_continue(parent_id, format_collab_continue_prompt)
        .await
    {
        debug!(parent_id, "协作自动继续跳过或失败: {err}");
    }
}

async fn on_session_updated(coord: &Arc<TeamCoordinator>, session: Session) {
    if session.parent_id.is_none() {
        // 若此前为子会话且刚被脱离，清理残留的待回答提问跟踪项。
        coord
            .pending_questions
            .lock()
            .await
            .retain(|_, q| q.child_id != session.id);
        if session.archived {
            coord.revoke_session_token(&session.id);
            coord
                .pending_questions
                .lock()
                .await
                .retain(|_, q| q.parent_id != session.id);
            return;
        }
        if session.status == SessionStatus::Error {
            escalate_all_questions_for_parent(coord, &session.id).await;
        }
    } else if session.archived {
        coord
            .pending_questions
            .lock()
            .await
            .retain(|_, q| q.child_id != session.id);
    }
}

async fn on_child_question(
    coord: &Arc<TeamCoordinator>,
    child_id: &str,
    request_id: String,
    prompt: String,
) {
    let Ok(child) = coord.sessions.get_session(child_id).await else {
        return;
    };
    let Some(parent_id) = child.parent_id.clone() else {
        let _ = coord.sessions.escalate_request(child_id, &request_id).await;
        return;
    };
    if child.archived {
        return;
    }
    let Ok(parent) = coord.sessions.get_session(&parent_id).await else {
        let _ = coord.sessions.escalate_request(child_id, &request_id).await;
        return;
    };
    if parent.archived || parent.status == SessionStatus::Error {
        let _ = coord.sessions.escalate_request(child_id, &request_id).await;
        return;
    }

    coord.pending_questions.lock().await.insert(
        request_id.clone(),
        PendingQuestion {
            child_id: child_id.to_owned(),
            parent_id: parent_id.clone(),
            prompt: prompt.clone(),
        },
    );

    // 定时超时自动上报给人，并监听停机信号避免滞留内存。
    let esc_coord = Arc::clone(coord);
    let esc_child = child_id.to_owned();
    let esc_req = request_id.clone();
    let esc_stop = Arc::clone(&coord.shutdown);
    let timeout = coord.escalation_timeout;
    tokio::spawn(async move {
        tokio::select! {
            _ = esc_stop.notified() => return,
            _ = tokio::time::sleep(timeout) => {}
        }
        let still_pending = esc_coord
            .pending_questions
            .lock()
            .await
            .remove(&esc_req)
            .is_some();
        if still_pending {
            let _ = esc_coord
                .sessions
                .escalate_request(&esc_child, &esc_req)
                .await;
        }
    });

    let wake = format!(
        "[系统通知] 子会话「{}」（child_id: {}）发起普通提问（request_id: {}）：\n{}\n请调用 `mesh_team_decide_request` 回答（action=\"answer\"）或上报给人处理（action=\"escalate\"）；{} 秒内未处理将自动上报给人。",
        child.title,
        child.id,
        request_id,
        prompt,
        coord.escalation_timeout.as_secs(),
    );
    if let Err(err) = coord.sessions.send_system_message(&parent_id, wake).await {
        debug!(parent_id = %parent_id, "路由子会话提问给父会话失败，立即上报给人: {err}");
        coord.pending_questions.lock().await.remove(&request_id);
        let _ = coord.sessions.escalate_request(child_id, &request_id).await;
    }
}

async fn escalate_all_questions_for_parent(coord: &Arc<TeamCoordinator>, parent_id: &str) {
    let targets: Vec<(String, String)> = {
        let mut map = coord.pending_questions.lock().await;
        let ids: Vec<String> = map
            .iter()
            .filter(|(_, item)| item.parent_id == parent_id)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| map.remove(&id).map(|item| (item.child_id, id)))
            .collect()
    };
    for (child_id, req_id) in targets {
        let _ = coord.sessions.escalate_request(&child_id, &req_id).await;
    }
}

/// 事件流滞后补偿对账：刷新授权、防待提问死锁，并为空闲顶层会话补跑未处理的协作自动继续。
async fn reconcile_after_lag(coord: &Arc<TeamCoordinator>) {
    coord.refresh_delegation().await;
    let Ok(active) = coord.sessions.list_sessions(false, None).await else {
        return;
    };
    let tracked_ids: HashSet<String> = coord
        .pending_questions
        .lock()
        .await
        .keys()
        .cloned()
        .collect();
    for session in active {
        if session.parent_id.is_some() {
            if session.status == SessionStatus::WaitingApproval
                && let Ok(detail) = coord
                    .sessions
                    .get_session_detail(&session.id, None, Some(1))
                    .await
            {
                for req in detail.pending_questions {
                    if req.awaiting_parent && !tracked_ids.contains(&req.id) {
                        let _ = coord.sessions.escalate_request(&session.id, &req.id).await;
                    }
                }
            }
        } else if session.status == SessionStatus::Idle {
            try_continue_parent(coord, &session.id).await;
        }
    }
}

/// 生成单次合并协作续跑提示词：明示每项子会话、轮次与 `mesh_team_read_child` 获取方式，
/// 并随条目规模自动压缩格式，确保总长严格低于会话层截断上限而不吞掉任何有效任务。
pub(super) fn format_collab_continue_prompt(pending: &[PendingCollabTurn]) -> String {
    if pending.is_empty() {
        return String::new();
    }
    let mut seen = HashSet::with_capacity(pending.len());
    let unique: Vec<&PendingCollabTurn> = pending
        .iter()
        .filter(|item| seen.insert(item.turn.turn_id.as_str()))
        .collect();

    let detailed = render_detailed(&unique);
    if detailed.chars().count() <= SAFE_CONTINUE_PROMPT_CHARS {
        return detailed;
    }
    let grouped = render_grouped(&unique, true);
    if grouped.chars().count() <= SAFE_CONTINUE_PROMPT_CHARS {
        return grouped;
    }
    render_grouped(&unique, false)
}

fn render_detailed(items: &[&PendingCollabTurn]) -> String {
    let mut out = format!(
        "[协作结果待处理] 共有 {} 轮未处理的协作已完成。请调用 `mesh_team_read_child(child_id, turn_id)` 读取对应轮次结果（如需总览可调 `mesh_team_list_children`）：\n",
        items.len()
    );
    for item in items {
        let title = compact_inline(&item.child_title, TITLE_PREVIEW_CHARS);
        let status = match item.turn.status {
            CollabTurnStatus::Error => "失败",
            _ => "完成",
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

fn render_grouped(items: &[&PendingCollabTurn], include_turn_ids: bool) -> String {
    let mut order: Vec<&str> = Vec::new();
    let mut by_child: HashMap<&str, Vec<&PendingCollabTurn>> = HashMap::new();
    for item in items {
        let cid = item.turn.child_id.as_str();
        if !by_child.contains_key(cid) {
            order.push(cid);
        }
        by_child.entry(cid).or_default().push(item);
    }
    let hint = if include_turn_ids {
        "请调用 `mesh_team_read_child(child_id, turn_id)` 获取各轮结果："
    } else {
        "请先调用 `mesh_team_list_children` 获取各轮 `turn_id`，再调用 `mesh_team_read_child(child_id, turn_id)` 获取结果："
    };
    let mut out = format!(
        "[协作结果待处理] 共 {} 项子会话、{} 轮未处理已完成。{hint}\n",
        order.len(),
        items.len()
    );
    for (idx, cid) in order.iter().enumerate() {
        let Some(turns) = by_child.get(cid) else {
            continue;
        };
        let parts: Vec<String> = turns
            .iter()
            .map(|item| {
                let tag = if item.turn.status == CollabTurnStatus::Error {
                    "err"
                } else {
                    "ok"
                };
                if include_turn_ids {
                    format!("r{}:{}({})", item.turn.round, item.turn.turn_id, tag)
                } else {
                    format!("r{}({})", item.turn.round, tag)
                }
            })
            .collect();
        let line = format!("- child_id={cid} rounds=[{}]\n", parts.join(","));
        if !include_turn_ids
            && out.chars().count() + line.chars().count() + 120 > SAFE_CONTINUE_PROMPT_CHARS
        {
            let rest_children = order.len() - idx;
            let rest_turns: usize = order[idx..]
                .iter()
                .filter_map(|id| by_child.get(id))
                .map(Vec::len)
                .sum();
            out.push_str(&format!(
                "- 其余 {rest_children} 项子会话（{rest_turns} 轮）请调用 `mesh_team_list_children` 查看完整列表并逐项 `mesh_team_read_child` 读取。\n"
            ));
            break;
        }
        out.push_str(&line);
    }
    out
}

fn compact_inline(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (idx, ch) in flat.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}
