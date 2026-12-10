//! 内置总控 MCP 工具业务执行分派（Schema 与白名单见 `schema.rs`）。

use std::path::PathBuf;
use std::sync::Arc;

use mesh_protocol::{ApprovalDecision, DecisionActor, Event, Session, SessionStatus};
use serde_json::{Value, json};
use tracing::warn;

use crate::team::TeamCoordinator;
use crate::team::scheduler::{
    ChildTaskKind, drain_row_queue, send_or_queue_followup, spawn_or_queue_child, worktree_dir_for,
};

const READ_CHILD_TEXT_GUARD: usize = 16_000;

/// 统一执行单个总控 MCP 工具调用，严格校验父子归属关系与单层边界。
pub(super) async fn call_tool(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    tool: &str,
    args: &Value,
) -> Result<String, String> {
    let parent = coord
        .sessions
        .get_session(parent_id)
        .await
        .map_err(|err| format!("父会话不存在: {err}"))?;
    if parent.archived {
        return Err("父会话已归档，禁止调度子会话".into());
    }
    if parent.parent_id.is_some() {
        return Err("子会话不能再调用总控 MCP 拉起孙会话".into());
    }
    let result = match tool {
        "mesh_team_list_roster" => handle_list_roster(coord, &parent).await?,
        "mesh_team_list_children" => handle_list_children(coord, &parent).await?,
        "mesh_team_spawn_child" => handle_spawn_child(coord, &parent, args).await?,
        "mesh_team_send_to_child" => handle_send_to_child(coord, &parent, args).await?,
        "mesh_team_read_child" => handle_read_child(coord, &parent, args).await?,
        "mesh_team_stop_child" => handle_stop_child(coord, &parent, args).await?,
        "mesh_team_worktree_summary" => handle_worktree_summary(coord, &parent, args).await?,
        "mesh_team_worktree_merge" => handle_worktree_merge(coord, &parent, args).await?,
        "mesh_team_worktree_discard" => handle_worktree_discard(coord, &parent, args).await?,
        "mesh_team_decide_request" => handle_decide_request(coord, &parent, args).await?,
        other => return Err(format!("未知总控工具: {other}")),
    };
    serde_json::to_string_pretty(&result).map_err(|err| err.to_string())
}

async fn handle_list_roster(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
) -> Result<Value, String> {
    let state = coord.state.lock().await;
    let rows: Vec<Value> = parent
        .roster
        .rows
        .iter()
        .map(|row| {
            json!({
                "row_id": row.id,
                "provider": row.provider,
                "model": row.model,
                "effort": row.effort,
                "fast": row.fast,
                "thinking": row.thinking,
                "permission": row.permission.unwrap_or(parent.permission),
                "count": row.count,
                "running": state.running_count(&parent.id, &row.id),
                "queued": state.queued_count(&parent.id, &row.id),
            })
        })
        .collect();
    Ok(json!({
        "parent_id": parent.id,
        "silent_wake_minutes": parent.roster.silent_wake_minutes,
        "rows": rows,
    }))
}

async fn handle_list_children(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
) -> Result<Value, String> {
    let sessions = coord
        .sessions
        .list_sessions(false, None)
        .await
        .map_err(|err| err.to_string())?;
    let state = coord.state.lock().await;
    let children: Vec<Value> = sessions
        .into_iter()
        .filter(|s| s.parent_id.as_deref() == Some(parent.id.as_str()))
        .map(|s| {
            let pending: Vec<Value> = state
                .pending_escalations
                .iter()
                .filter(|(_, item)| item.child_id == s.id)
                .map(|(req_id, item)| {
                    json!({
                        "request_id": req_id,
                        "kind": item.kind,
                        "summary": item.summary,
                    })
                })
                .collect();
            json!({
                "child_id": s.id,
                "title": s.title,
                "row_id": s.roster_row_id,
                "provider": s.provider,
                "model": s.model,
                "status": s.status,
                "permission": s.permission,
                "worktree_branch": s.worktree_branch,
                "cwd": s.cwd,
                "pending_for_parent": pending,
                "updated_at": s.updated_at,
            })
        })
        .collect();
    let queued: Vec<Value> = state
        .queued_tasks
        .iter()
        .filter(|t| t.parent_id == parent.id)
        .map(|t| json!({ "queue_id": t.queue_id, "row_id": t.row_id }))
        .collect();
    Ok(json!({ "children": children, "queued_tasks": queued }))
}

async fn handle_spawn_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let row_id = required_str(args, "row_id")?;
    let task = required_str(args, "task")?;
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let use_worktree = args
        .get("use_worktree")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let row = parent
        .roster
        .rows
        .iter()
        .find(|r| r.id == row_id)
        .cloned()
        .ok_or_else(|| format!("编组行不存在: {row_id}"))?;
    spawn_or_queue_child(coord, parent, &row, title, task.to_owned(), use_worktree).await
}

async fn handle_send_to_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let child_id = required_str(args, "child_id")?;
    let message = required_str(args, "message")?;
    let child = load_owned_child(coord, parent, child_id).await?;
    if child.archived {
        return Err("子会话已归档，无法续聊".into());
    }
    if parent.permission != mesh_protocol::PermissionMode::Auto
        && child.permission == mesh_protocol::PermissionMode::Auto
    {
        return Err("Ask 模式父会话无权向 Auto 模式子会话派发指令".into());
    }
    let row = child
        .roster_row_id
        .as_deref()
        .and_then(|rid| parent.roster.rows.iter().find(|r| r.id == rid))
        .or_else(|| parent.roster.rows.first())
        .cloned()
        .ok_or_else(|| "当前父会话未配置任何编组行".to_string())?;
    send_or_queue_followup(coord, parent, &child, &row, message.to_owned()).await
}

async fn handle_read_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let child = load_owned_child(coord, parent, required_str(args, "child_id")?).await?;
    let detail = coord
        .sessions
        .get_session_detail(&child.id, None, Some(200))
        .await
        .map_err(|err| err.to_string())?;

    let mut latest_text = String::new();
    let mut last_error: Option<String> = None;
    for env in &detail.events {
        match &env.event {
            Event::TurnStarted { .. } => {
                latest_text.clear();
                last_error = None;
            }
            Event::TextDelta { text } => latest_text.push_str(text),
            Event::TurnFinished {
                error: Some(err), ..
            } => {
                last_error = Some(err.detail.clone());
            }
            _ => {}
        }
    }
    if latest_text.chars().count() > READ_CHILD_TEXT_GUARD {
        let tail: String = latest_text
            .chars()
            .rev()
            .take(READ_CHILD_TEXT_GUARD)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        latest_text = format!("…(前文已省略)\n{tail}");
    }
    let archive_after = args
        .get("archive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let can_archive = archive_after
        && !detail.session.archived
        && !matches!(
            detail.session.status,
            SessionStatus::Running | SessionStatus::WaitingApproval
        )
        && detail.pending_approvals.is_empty()
        && detail.pending_questions.is_empty();
    let archived = if can_archive {
        archive_owned_child(coord, parent, &detail.session)
            .await
            .is_ok()
    } else {
        detail.session.archived
    };
    Ok(json!({
        "child_id": detail.session.id,
        "title": detail.session.title,
        "status": detail.session.status,
        "archived": archived,
        "worktree_branch": detail.session.worktree_branch,
        "latest_output": latest_text,
        "last_error": last_error,
        "pending_approvals": detail.pending_approvals,
        "pending_questions": detail.pending_questions,
    }))
}

async fn archive_owned_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    child: &Session,
) -> Result<(), String> {
    coord
        .sessions
        .stop_and_archive_session(&child.id)
        .await
        .map_err(|err| err.to_string())?;
    // 无论 worktree 清理是否出错，先无条件回收槽位、待上报记录与关联排队追问，绝不泄漏槽位。
    let removed = {
        let mut state = coord.state.lock().await;
        state
            .pending_escalations
            .retain(|_, e| e.child_id != child.id);
        state.queued_tasks.retain(|t| match &t.kind {
            ChildTaskKind::FollowUp { child_id, .. } => child_id != &child.id,
            ChildTaskKind::Spawn { .. } => true,
        });
        state.running_children.remove(&child.id)
    };
    if let Some(entry) = removed {
        drain_row_queue(coord, &entry.parent_id, &entry.row_id).await;
    }
    if let Some(branch) = child.worktree_branch.as_deref()
        && let Ok(Some(root)) = parent_repo_root(coord, parent).await
    {
        let wt_dir = worktree_dir_for(&coord.data_dir, &child.id);
        if let Err(err) = coord
            .git
            .remove_worktree(&root, &wt_dir, branch, false)
            .await
        {
            warn!(child_id = %child.id, "归档子会话清理 worktree 失败: {err}");
        }
    }
    Ok(())
}

async fn handle_stop_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let child = load_owned_child(coord, parent, required_str(args, "child_id")?).await?;
    let archive = args
        .get("archive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if archive {
        archive_owned_child(coord, parent, &child).await?;
        return Ok(json!({ "status": "archived", "child_id": child.id }));
    }
    let _ = coord.sessions.interrupt_session(&child.id).await;
    Ok(json!({ "status": "interrupt_requested", "child_id": child.id }))
}

async fn handle_worktree_summary(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let (child, root, branch, wt_dir) = resolve_child_worktree(coord, parent, args).await?;
    let summary = coord
        .git
        .summarize_worktree(&root, &wt_dir, &branch)
        .await
        .map_err(|err| err.to_string())?;
    Ok(json!({
        "child_id": child.id,
        "branch": summary.branch,
        "base_branch": summary.base_branch,
        "commits_ahead": summary.commits_ahead,
        "dirty_files": summary.dirty_files,
        "diff_stat": summary.diff_stat,
    }))
}

async fn handle_worktree_merge(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    if parent.permission != mesh_protocol::PermissionMode::Auto {
        return Err(
            "Ask 模式父会话无权自动合并工作区分支，请由管理员在 Auto 模式或手动确认执行".into(),
        );
    }
    let (child, root, branch, wt_dir) = resolve_child_worktree(coord, parent, args).await?;
    if matches!(
        child.status,
        SessionStatus::Running | SessionStatus::WaitingApproval
    ) {
        return Err("子会话仍在运行或等待审批，请等待完成后再合并 worktree".into());
    }
    let msg = args
        .get("commit_message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    // 合并删除目录前先停掉子会话热进程，释放目录句柄并防止续聊在已删目录中执行。
    let _ = coord.sessions.force_stop_session(&child.id).await;
    let summary = coord
        .git
        .merge_worktree(
            &root,
            &wt_dir,
            &branch,
            child.worktree_base_branch.as_deref(),
            &msg,
        )
        .await
        .map_err(|err| err.to_string())?;
    let _ = coord
        .sessions
        .clear_worktree_branch(&child.id, parent.cwd.clone())
        .await;
    Ok(json!({
        "status": "merged",
        "child_id": child.id,
        "branch": branch,
        "summary": summary
    }))
}

async fn handle_worktree_discard(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    if parent.permission != mesh_protocol::PermissionMode::Auto {
        return Err("Ask 模式父会话无权自动丢弃工作区分支，请由管理员确认执行".into());
    }
    let (child, root, branch, wt_dir) = resolve_child_worktree(coord, parent, args).await?;
    if matches!(
        child.status,
        SessionStatus::Running | SessionStatus::WaitingApproval
    ) {
        return Err("子会话仍在运行或等待审批，请先停止该子会话后再丢弃 worktree".into());
    }
    let _ = coord.sessions.force_stop_session(&child.id).await;
    coord
        .git
        .remove_worktree(&root, &wt_dir, &branch, true)
        .await
        .map_err(|err| err.to_string())?;
    let _ = coord
        .sessions
        .clear_worktree_branch(&child.id, parent.cwd.clone())
        .await;
    Ok(json!({ "status": "discarded", "child_id": child.id, "branch": branch }))
}

async fn handle_decide_request(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let child = load_owned_child(coord, parent, required_str(args, "child_id")?).await?;
    let request_id = required_str(args, "request_id")?.to_owned();
    let action = required_str(args, "action")?;
    // 严格在校验与执行成功后再移除超时升级记录，避免一次参数错误杀掉 90 秒保底升级定时器。
    let reply = match action {
        "allow" => {
            if parent.permission != mesh_protocol::PermissionMode::Auto {
                return Err(
                    "Ask 模式父会话无权批准子会话工具执行，请使用 action=\"escalate\" 上报给管理员"
                        .into(),
                );
            }
            coord
                .sessions
                .respond_approval_as(
                    &child.id,
                    &request_id,
                    ApprovalDecision::Allow,
                    DecisionActor::ParentSession,
                )
                .await
                .map_err(|err| err.to_string())?;
            json!({ "status": "allowed", "request_id": request_id })
        }
        "deny" => {
            coord
                .sessions
                .respond_approval_as(
                    &child.id,
                    &request_id,
                    ApprovalDecision::Deny,
                    DecisionActor::ParentSession,
                )
                .await
                .map_err(|err| err.to_string())?;
            json!({ "status": "denied", "request_id": request_id })
        }
        "answer" => {
            let answer = required_str(args, "answer")?;
            coord
                .sessions
                .respond_question_as(&child.id, &request_id, answer, DecisionActor::ParentSession)
                .await
                .map_err(|err| err.to_string())?;
            json!({ "status": "answered", "request_id": request_id })
        }
        "escalate" => {
            let escalated = coord
                .sessions
                .escalate_request(&child.id, &request_id)
                .await
                .map_err(|err| err.to_string())?;
            json!({ "status": "escalated", "request_id": request_id, "changed": escalated })
        }
        other => return Err(format!("不支持的 action: {other}")),
    };
    coord
        .state
        .lock()
        .await
        .pending_escalations
        .remove(&request_id);
    Ok(reply)
}

async fn load_owned_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    child_id: &str,
) -> Result<Session, String> {
    let child = coord
        .sessions
        .get_session(child_id)
        .await
        .map_err(|err| format!("子会话不存在: {err}"))?;
    if child.parent_id.as_deref() != Some(parent.id.as_str()) {
        return Err(format!("子会话 {child_id} 不属于当前父会话，无权操作"));
    }
    Ok(child)
}

async fn parent_repo_root(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
) -> Result<Option<PathBuf>, String> {
    let Some(dir) = parent.cwd.as_deref() else {
        return Ok(None);
    };
    coord
        .git
        .repo_root(&PathBuf::from(dir))
        .await
        .map_err(|err| err.to_string())
}

async fn resolve_child_worktree(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<(Session, PathBuf, String, PathBuf), String> {
    let child = load_owned_child(coord, parent, required_str(args, "child_id")?).await?;
    let Some(branch) = child.worktree_branch.clone() else {
        return Err("该子会话未启用隔离 Git worktree".into());
    };
    let Some(root) = parent_repo_root(coord, parent).await? else {
        return Err("父会话目录不是有效的 Git 仓库".into());
    };
    let wt_dir = worktree_dir_for(&coord.data_dir, &child.id);
    Ok((child, root, branch, wt_dir))
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("缺少必填字符串参数: {key}"))
}
