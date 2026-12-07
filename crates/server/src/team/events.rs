//! 总控事件循环与看门狗：处理子会话完工唤醒、审批/提问路由与超时上报、父会话归档级联清理及无输出看门狗。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mesh_protocol::{Event, EventEnvelope, Session, SessionStatus};
use tokio::sync::Notify;
use tracing::{debug, warn};

use crate::team::TeamCoordinator;
use crate::team::scheduler::{PendingEscalation, drain_row_queue, worktree_dir_for};

/// 订阅全局事件流：处理子会话完工唤醒、队列出队、审批/提问路由、输出保活与父会话归档级联清理。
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
                warn!(skipped, "总控事件订阅出现滞后，已继续处理后续事件");
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
    }
}

async fn handle_event(coord: &Arc<TeamCoordinator>, env: EventEnvelope) {
    let Some(sid) = env.session_id.as_deref() else {
        return;
    };
    match env.event {
        Event::TextDelta { .. }
        | Event::ThinkingDelta { .. }
        | Event::ToolStarted { .. }
        | Event::ToolFinished { .. } => {
            if let Some(entry) = coord.state.lock().await.running_children.get_mut(sid) {
                entry.last_output_at = Instant::now();
            }
        }
        Event::TurnFinished {
            ok,
            interrupted,
            error,
            ..
        } => {
            on_child_turn_finished(coord, sid, ok, interrupted, error.map(|e| e.detail)).await;
        }
        Event::ApprovalRequested { request } if request.awaiting_parent => {
            on_child_request(
                coord,
                sid,
                request.id,
                "approval",
                format!("工具 `{}` 请求审批：{}", request.tool_name, request.summary),
            )
            .await;
        }
        Event::QuestionRequested { request } if request.awaiting_parent => {
            on_child_request(
                coord,
                sid,
                request.id,
                "question",
                format!("子会话发起提问：{}", request.prompt),
            )
            .await;
        }
        Event::ApprovalResolved { approval_id, .. } => {
            coord
                .state
                .lock()
                .await
                .pending_escalations
                .remove(&approval_id);
        }
        Event::QuestionResolved { question_id, .. } => {
            coord
                .state
                .lock()
                .await
                .pending_escalations
                .remove(&question_id);
        }
        Event::RequestEscalated { request_id } => {
            coord
                .state
                .lock()
                .await
                .pending_escalations
                .remove(&request_id);
        }
        Event::SessionUpdated { session } => {
            if session.parent_id.is_none() && session.archived {
                cascade_archive_parent(coord, &session).await;
            } else if session.parent_id.is_none() && session.status == SessionStatus::Error {
                escalate_all_for_parent(coord, &session.id).await;
            }
        }
        _ => {}
    }
}

async fn on_child_turn_finished(
    coord: &Arc<TeamCoordinator>,
    child_id: &str,
    ok: bool,
    interrupted: bool,
    error_detail: Option<String>,
) {
    let removed = coord.state.lock().await.running_children.remove(child_id);
    let Some(entry) = removed else {
        return;
    };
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
    note.push_str("\n请调用 `mesh_team_read_child` 读取详细结果并向用户汇总或继续调度。");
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
    if parent.archived || parent.status == SessionStatus::Error {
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

    // 定时 90 秒（可配置）超时自动升级上报给人，绝不无限卡死子会话。
    let esc_coord = Arc::clone(coord);
    let esc_child = child_id.to_owned();
    let esc_req = request_id.clone();
    let timeout = coord.escalation_timeout;
    tokio::spawn(async move {
        tokio::time::sleep(timeout).await;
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

/// 父会话归档联动：取消全部排队任务、停掉并归档所有子会话、清理 worktree 目录（保留未合并分支）。
async fn cascade_archive_parent(coord: &Arc<TeamCoordinator>, parent: &Session) {
    {
        let mut state = coord.state.lock().await;
        state.queued_tasks.retain(|t| t.parent_id != parent.id);
        state
            .running_children
            .retain(|_, c| c.parent_id != parent.id);
        state
            .pending_escalations
            .retain(|_, e| e.parent_id != parent.id);
    }
    let Ok(all) = coord.sessions.list_sessions(false, None).await else {
        return;
    };
    let repo_root = match parent.cwd.as_deref() {
        Some(dir) => coord
            .git
            .repo_root(&PathBuf::from(dir))
            .await
            .ok()
            .flatten(),
        None => None,
    };
    for child in all
        .into_iter()
        .filter(|s| s.parent_id.as_deref() == Some(parent.id.as_str()))
    {
        let _ = coord.sessions.stop_and_archive_session(&child.id).await;
        if let (Some(root), Some(branch)) = (&repo_root, child.worktree_branch.as_deref()) {
            let wt_dir = worktree_dir_for(&coord.data_dir, &child.id);
            let _ = coord
                .git
                .remove_worktree(root, &wt_dir, branch, false)
                .await;
        }
    }
}

/// 无输出看门狗：定期检查运行中子会话，超过父会话配置的 `silent_wake_minutes` 无输出时唤醒父会话。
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

async fn check_silent_children(coord: &Arc<TeamCoordinator>) {
    let snapshot: Vec<(String, String, Instant, Option<Instant>)> = {
        let state = coord.state.lock().await;
        state
            .running_children
            .iter()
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
    for (child_id, parent_id, last_output_at, last_wake_at) in snapshot {
        let Ok(parent) = coord.sessions.get_session(&parent_id).await else {
            continue;
        };
        if parent.archived || parent.roster.silent_wake_minutes == 0 {
            continue;
        }
        let threshold = Duration::from_secs(u64::from(parent.roster.silent_wake_minutes) * 60);
        if now.duration_since(last_output_at) < threshold {
            continue;
        }
        if last_wake_at.is_some_and(|w| now.duration_since(w) < threshold) {
            continue;
        }
        if let Some(entry) = coord.state.lock().await.running_children.get_mut(&child_id) {
            entry.last_wake_at = Some(now);
        }
        let title = coord
            .sessions
            .get_session(&child_id)
            .await
            .map(|s| s.title)
            .unwrap_or_else(|_| child_id.clone());
        let note = format!(
            "[系统通知] 子会话「{title}」（child_id: {child_id}）已超过 {} 分钟无新输出，请调用 `mesh_team_read_child` 检查状态，决定继续等待、插话引导或停止该子会话。",
            parent.roster.silent_wake_minutes
        );
        let _ = coord.sessions.send_system_message(&parent_id, note).await;
    }
}
