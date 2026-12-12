//! 总控事件循环与看门狗：处理子会话完工唤醒、审批/提问路由与超时上报、编组与归档联动及无输出看门狗。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mesh_protocol::{Event, EventEnvelope, PermissionMode, Session, SessionStatus};
use tokio::sync::Notify;
use tracing::{debug, warn};

use crate::team::TeamCoordinator;
use crate::team::scheduler::drain_row_queue;
use crate::team::state::{PendingEscalation, RunningChild};

/// 订阅全局事件流：轻量内存状态原地更新，重 I/O 处理异步派发防 `broadcast::Lagged` 丢核心事件。
pub(super) async fn run_event_loop(coord: Arc<TeamCoordinator>, shutdown: Arc<Notify>) {
    let mut rx = coord.sessions.subscribe();
    loop {
        let next = tokio::select! {
            _ = shutdown.notified() => break,
            ev = rx.recv() => ev,
        };
        match next {
            Ok(env) => handle_event(&coord, env).await,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                warn!(skipped, "总控事件订阅出现滞后，已触发后台全量状态对账");
                let c = Arc::clone(&coord);
                tokio::spawn(async move {
                    reconcile_after_lag(&c).await;
                });
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
    }
}

enum FinishedTurnAction {
    Parent(RunningChild),
    DrainDirect(Vec<(String, String)>),
}

async fn handle_event(coord: &Arc<TeamCoordinator>, env: EventEnvelope) {
    let Some(sid) = env.session_id.clone() else {
        return;
    };
    match env.event {
        Event::TextDelta { .. }
        | Event::ThinkingDelta { .. }
        | Event::ToolStarted { .. }
        | Event::ToolFinished { .. } => {
            if let Some(entry) = coord.state.lock().await.running_children.get_mut(&sid)
                && entry.started
            {
                entry.last_output_at = Instant::now();
            }
        }
        Event::TurnStarted { turn_id, .. } => {
            let mut state = coord.state.lock().await;
            if let Some(entry) = state.running_children.get_mut(&sid)
                && entry.turn_id == turn_id
            {
                entry.started = true;
                entry.last_output_at = Instant::now();
            } else {
                // 不匹配的轮次绝不绑定也不消耗父预留，按非父派发轮次独立记录。
                state.direct_turns.insert(sid, turn_id);
            }
        }
        Event::TurnFinished {
            turn_id,
            ok,
            interrupted,
            error,
            ..
        } => {
            let action = {
                let mut state = coord.state.lock().await;
                let matches_parent = state
                    .running_children
                    .get(&sid)
                    .is_some_and(|e| e.turn_id == turn_id);
                if matches_parent {
                    state
                        .running_children
                        .remove(&sid)
                        .map(FinishedTurnAction::Parent)
                } else {
                    let has_parent_reservation = state.running_children.contains_key(&sid);
                    if !has_parent_reservation
                        || state
                            .direct_turns
                            .get(&sid)
                            .is_some_and(|tid| tid == &turn_id)
                    {
                        state.direct_turns.remove(&sid);
                    }
                    if has_parent_reservation {
                        None
                    } else {
                        let rows = state.queued_followup_rows(&sid);
                        (!rows.is_empty()).then_some(FinishedTurnAction::DrainDirect(rows))
                    }
                }
            };
            match action {
                Some(FinishedTurnAction::Parent(entry)) => {
                    let c = Arc::clone(coord);
                    let detail = error.map(|e| e.detail);
                    tokio::spawn(async move {
                        on_child_turn_finished(&c, &sid, entry, ok, interrupted, detail).await;
                    });
                }
                Some(FinishedTurnAction::DrainDirect(rows)) => {
                    let c = Arc::clone(coord);
                    tokio::spawn(async move {
                        for (parent_id, row_id) in rows {
                            drain_row_queue(&c, &parent_id, &row_id).await;
                        }
                    });
                }
                None => {}
            }
        }
        Event::ApprovalRequested { request } if request.awaiting_parent => {
            let summary = format!("工具 `{}` 请求审批：{}", request.tool_name, request.summary);
            dispatch_child_request(coord, sid, request.id, "approval", summary).await;
        }
        Event::QuestionRequested { request } if request.awaiting_parent => {
            let summary = format!("子会话发起提问：{}", request.prompt);
            dispatch_child_request(coord, sid, request.id, "question", summary).await;
        }
        Event::ApprovalResolved { approval_id, .. } => {
            let mut state = coord.state.lock().await;
            state.pending_escalations.remove(&approval_id);
            if let Some(entry) = state.running_children.get_mut(&sid) {
                entry.last_output_at = Instant::now();
            }
        }
        Event::QuestionResolved { question_id, .. } => {
            let mut state = coord.state.lock().await;
            state.pending_escalations.remove(&question_id);
            if let Some(entry) = state.running_children.get_mut(&sid) {
                entry.last_output_at = Instant::now();
            }
        }
        Event::RequestEscalated { request_id, .. } => {
            coord
                .state
                .lock()
                .await
                .pending_escalations
                .remove(&request_id);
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

async fn dispatch_child_request(
    coord: &Arc<TeamCoordinator>,
    sid: String,
    req_id: String,
    kind: &'static str,
    summary: String,
) {
    let is_parent_turn = coord
        .state
        .lock()
        .await
        .running_children
        .get(&sid)
        .is_some_and(|e| e.started);
    let c = Arc::clone(coord);
    if is_parent_turn {
        tokio::spawn(async move {
            on_child_request(&c, &sid, req_id, kind, summary).await;
        });
    } else {
        // 用户直聊子会话触发的审批/提问不唤醒父会话，直接上报给人处理。
        tokio::spawn(async move {
            let _ = c.sessions.escalate_request(&sid, &req_id).await;
        });
    }
}

async fn on_session_updated(coord: &Arc<TeamCoordinator>, session: Session) {
    if session.parent_id.is_none() {
        coord.revoke_stale_token(&session);
        if session.archived {
            let mut state = coord.state.lock().await;
            state.queued_tasks.retain(|t| t.parent_id != session.id);
            state
                .running_children
                .retain(|_, c| c.parent_id != session.id);
            state
                .pending_escalations
                .retain(|_, e| e.parent_id != session.id);
            state.direct_turns.remove(&session.id);
            return;
        }
        if session.status == SessionStatus::Error {
            escalate_all_for_parent(coord, &session.id).await;
        }
        // 编组变更联动：清理已被删行的排队任务，并对现有编组行尝试释放新增空槽。
        let active_rows: HashSet<String> =
            session.roster.rows.iter().map(|r| r.id.clone()).collect();
        let rows_to_drain: Vec<String> = {
            let mut state = coord.state.lock().await;
            state
                .queued_tasks
                .retain(|t| t.parent_id != session.id || active_rows.contains(&t.row_id));
            session
                .roster
                .rows
                .iter()
                .filter(|r| state.queued_count(&session.id, &r.id) > 0)
                .map(|r| r.id.clone())
                .collect()
        };
        for row_id in rows_to_drain {
            drain_row_queue(coord, &session.id, &row_id).await;
        }
    } else if session.archived {
        on_child_archived(coord, &session).await;
    }
}

/// 子会话停机归档后，仅回收编组资源，不重复清理工作目录。
async fn on_child_archived(coord: &Arc<TeamCoordinator>, child: &Session) {
    let removed = {
        let mut state = coord.state.lock().await;
        state
            .pending_escalations
            .retain(|_, e| e.child_id != child.id);
        state.drop_followups_for_child(&child.id);
        state.direct_turns.remove(&child.id);
        state.running_children.remove(&child.id)
    };
    if let Some(entry) = removed {
        drain_row_queue(coord, &entry.parent_id, &entry.row_id).await;
    }
}

async fn on_child_turn_finished(
    coord: &Arc<TeamCoordinator>,
    child_id: &str,
    entry: RunningChild,
    ok: bool,
    interrupted: bool,
    error_detail: Option<String>,
) {
    drain_row_queue(coord, &entry.parent_id, &entry.row_id).await;

    let Ok(child) = coord.sessions.get_session(child_id).await else {
        return;
    };
    if child.archived {
        return;
    }
    let Ok(parent) = coord.sessions.get_session(&entry.parent_id).await else {
        return;
    };
    if parent.archived {
        return;
    }
    let status_text = if interrupted {
        "已被打断"
    } else if ok {
        "已完成本轮任务"
    } else {
        "执行出错"
    };
    let mut note = format!(
        "[系统通知] 子会话「{}」（id: {}，状态: {}）。",
        child.title, child.id, status_text
    );
    if let Some(detail) = error_detail.filter(|s| !s.trim().is_empty()) {
        note.push_str(&format!("\n错误信息：{detail}"));
    }
    if let Some(branch) = child.worktree_branch.as_deref() {
        note.push_str(&format!(
            "\n隔离分支：{branch}（可调用 `mesh_team_worktree_summary` 查看改动并决定合并或丢弃）"
        ));
    }
    note.push_str("\n请调用 `mesh_team_read_child` 读取详细结果并向用户汇总或继续调度；若该一次性子任务已收尾且无需后续追问，可直接传 `archive: true`（或调用 `mesh_team_stop_child(archive: true)`）及时归档，避免侧栏堆积。");
    if let Err(err) = coord.sessions.send_system_message(&parent.id, note).await {
        debug!(parent_id = %parent.id, "子会话完成后唤醒父会话失败: {err}");
    }
}

async fn on_child_request(
    coord: &Arc<TeamCoordinator>,
    child_id: &str,
    request_id: String,
    kind: &'static str,
    summary: String,
) {
    let Ok(child) = coord.sessions.get_session(child_id).await else {
        return;
    };
    let Some(parent_id) = child.parent_id.clone() else {
        return;
    };
    let Ok(parent) = coord.sessions.get_session(&parent_id).await else {
        let _ = coord.sessions.escalate_request(child_id, &request_id).await;
        return;
    };
    if parent.archived
        || parent.status == SessionStatus::Error
        || (kind == "approval" && parent.permission != PermissionMode::Auto)
    {
        // 非 Auto 模式的父会话无权替管理员审批子会话工具，收到工具审批请求立刻升级给人处理。
        let _ = coord.sessions.escalate_request(child_id, &request_id).await;
        return;
    }

    coord.state.lock().await.pending_escalations.insert(
        request_id.clone(),
        PendingEscalation {
            child_id: child_id.to_owned(),
            parent_id: parent_id.clone(),
            kind,
            summary: summary.clone(),
        },
    );

    // 定时 90 秒（可配置）超时自动升级上报给人，并监听停机信号避免滞留内存。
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
            .state
            .lock()
            .await
            .pending_escalations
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
        "[系统通知] 子会话「{}」（child_id: {}）有待你裁决的{}（request_id: {}）：\n{}\n请调用 `mesh_team_decide_request` 作出裁决（allow/deny/answer），若属于高风险操作请传 action=\"escalate\" 上报给人处理（{} 秒内未处理将自动上报）。",
        child.title,
        child.id,
        if kind == "approval" {
            "工具审批"
        } else {
            "提问"
        },
        request_id,
        summary,
        coord.escalation_timeout.as_secs(),
    );
    if let Err(err) = coord.sessions.send_system_message(&parent_id, wake).await {
        debug!(parent_id = %parent_id, "路由子会话审批给父会话失败，立即上报给人: {err}");
        coord
            .state
            .lock()
            .await
            .pending_escalations
            .remove(&request_id);
        let _ = coord.sessions.escalate_request(child_id, &request_id).await;
    }
}

async fn escalate_all_for_parent(coord: &Arc<TeamCoordinator>, parent_id: &str) {
    let targets: Vec<(String, String)> = {
        let mut state = coord.state.lock().await;
        let ids: Vec<String> = state
            .pending_escalations
            .iter()
            .filter(|(_, item)| item.parent_id == parent_id)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| {
                state
                    .pending_escalations
                    .remove(&id)
                    .map(|item| (item.child_id, id))
            })
            .collect()
    };
    for (child_id, req_id) in targets {
        let _ = coord.sessions.escalate_request(&child_id, &req_id).await;
    }
}

/// 事件流滞后后的补偿对账：清理已空闲/已归档但因丢事件滞留在 `running_children` 中的条目并出队。
async fn reconcile_after_lag(coord: &Arc<TeamCoordinator>) {
    let tracked: Vec<(String, String, String, String)> = {
        let state = coord.state.lock().await;
        state
            .running_children
            .iter()
            .filter(|(_, e)| e.started)
            .map(|(cid, e)| {
                (
                    cid.clone(),
                    e.parent_id.clone(),
                    e.row_id.clone(),
                    e.turn_id.clone(),
                )
            })
            .collect()
    };
    let mut rows_to_drain: HashSet<(String, String)> = HashSet::new();
    for (child_id, parent_id, row_id, turn_id) in tracked {
        match coord.sessions.get_session(&child_id).await {
            Ok(s)
                if s.archived || matches!(s.status, SessionStatus::Idle | SessionStatus::Error) =>
            {
                if coord
                    .state
                    .lock()
                    .await
                    .release_reservation(&child_id, &turn_id)
                {
                    rows_to_drain.insert((parent_id, row_id));
                }
            }
            Ok(s) if matches!(s.status, SessionStatus::WaitingApproval) => {
                // 广播溢出可能漏掉子会话待审批/提问事件：补扫未登记升级定时器的请求并直接上报给人防死锁。
                if let Ok(detail) = coord
                    .sessions
                    .get_session_detail(&child_id, None, Some(1))
                    .await
                {
                    let tracked_ids: HashSet<String> = coord
                        .state
                        .lock()
                        .await
                        .pending_escalations
                        .keys()
                        .cloned()
                        .collect();
                    for req in detail.pending_approvals {
                        if req.awaiting_parent && !tracked_ids.contains(&req.id) {
                            let _ = coord.sessions.escalate_request(&child_id, &req.id).await;
                        }
                    }
                    for req in detail.pending_questions {
                        if req.awaiting_parent && !tracked_ids.contains(&req.id) {
                            let _ = coord.sessions.escalate_request(&child_id, &req.id).await;
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(_) => {
                if coord
                    .state
                    .lock()
                    .await
                    .release_reservation(&child_id, &turn_id)
                {
                    rows_to_drain.insert((parent_id, row_id));
                }
            }
        }
    }
    let direct_ids: Vec<String> = {
        let state = coord.state.lock().await;
        state.direct_turns.keys().cloned().collect()
    };
    for sid in direct_ids {
        let finished = match coord.sessions.get_session(&sid).await {
            Ok(s) => s.archived || matches!(s.status, SessionStatus::Idle | SessionStatus::Error),
            Err(_) => true,
        };
        if finished {
            let mut state = coord.state.lock().await;
            state.direct_turns.remove(&sid);
            for key in state.queued_followup_rows(&sid) {
                rows_to_drain.insert(key);
            }
        }
    }
    for (parent_id, row_id) in rows_to_drain {
        drain_row_queue(coord, &parent_id, &row_id).await;
    }
}

/// 无输出看门狗：定期检查运行中子会话，超过父会话配置的 `silent_wake_minutes` 无输出时按父会话合并唤醒。
pub(super) async fn run_watchdog_loop(
    coord: Arc<TeamCoordinator>,
    interval: Duration,
    shutdown: Arc<Notify>,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = shutdown.notified() => break,
            _ = ticker.tick() => check_silent_children(&coord).await,
        }
    }
}

pub(super) async fn check_silent_children(coord: &Arc<TeamCoordinator>) {
    let snapshot: Vec<(String, String, Instant, Option<Instant>)> = {
        let state = coord.state.lock().await;
        state
            .running_children
            .iter()
            .filter(|(cid, c)| c.started || !state.direct_turns.contains_key(*cid))
            .map(|(cid, c)| {
                (
                    cid.clone(),
                    c.parent_id.clone(),
                    c.last_output_at,
                    c.last_wake_at,
                )
            })
            .collect()
    };
    let now = Instant::now();
    let mut grouped: HashMap<String, (u32, Vec<(String, String)>)> = HashMap::new();
    for (child_id, parent_id, last_output_at, last_wake_at) in snapshot {
        let Ok(parent) = coord.sessions.get_session(&parent_id).await else {
            continue;
        };
        if parent.archived
            || parent.status == SessionStatus::Error
            || parent.roster.silent_wake_minutes == 0
        {
            continue;
        }
        let threshold = Duration::from_secs(u64::from(parent.roster.silent_wake_minutes) * 60);
        if now.duration_since(last_output_at) < threshold {
            continue;
        }
        if last_wake_at.is_some_and(|w| now.duration_since(w) < threshold) {
            continue;
        }
        let Ok(child) = coord.sessions.get_session(&child_id).await else {
            continue;
        };
        // 跳过已归档、空闲或正在等待人工/父会话审批的子会话，避免误报风暴。
        if child.archived || child.status != SessionStatus::Running {
            continue;
        }
        // 二次核实仍在运行列表中，防止快照后刚好完工引发过期误唤醒。
        let still_running = {
            let mut state = coord.state.lock().await;
            if let Some(entry) = state.running_children.get_mut(&child_id) {
                entry.last_wake_at = Some(now);
                true
            } else {
                false
            }
        };
        if !still_running {
            continue;
        }
        grouped
            .entry(parent_id)
            .or_insert_with(|| (parent.roster.silent_wake_minutes, Vec::new()))
            .1
            .push((child.title, child_id));
    }

    for (parent_id, (mins, items)) in grouped {
        let list = items
            .iter()
            .map(|(title, cid)| format!("「{title}」（child_id: {cid}）"))
            .collect::<Vec<_>>()
            .join("、");
        let note = format!(
            "[系统通知] 子会话 {list} 已超过 {mins} 分钟无新输出，请调用 `mesh_team_read_child` 检查状态，决定继续等待、插话引导或停止。"
        );
        let _ = coord.sessions.send_system_message(&parent_id, note).await;
    }
}
