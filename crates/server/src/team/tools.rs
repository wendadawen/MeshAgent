//! 内置总控 MCP 工具定义与业务执行分派（全部工具带合规 MCP 注解以兼容 Codex `approvalPolicy: never`）。

use std::path::PathBuf;
use std::sync::Arc;

use mesh_protocol::{ApprovalDecision, DecisionActor, Event, Session, SessionStatus};
use serde_json::{Value, json};

use crate::team::TeamCoordinator;
use crate::team::scheduler::{
    drain_row_queue, send_or_queue_followup, spawn_or_queue_child, worktree_dir_for,
};

const READ_CHILD_TEXT_GUARD: usize = 16_000;

fn safe_annotations() -> Value {
    json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "openWorldHint": false
    })
}

/// 返回内置总控 MCP 暴露的全部工具清单（工具名均以 `mesh_team_` 开头）。
pub(super) fn tool_definitions() -> Value {
    json!([
        {
            "name": "mesh_team_list_roster",
            "description": "查看当前会话的子会话编组模板行（row_id、厂商、模型、并发上限与当前运行/排队数）",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": safe_annotations()
        },
        {
            "name": "mesh_team_list_children",
            "description": "列出当前父会话下所有未归档子会话（含状态、隔离分支、待裁决请求与排队任务）",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": safe_annotations()
        },
        {
            "name": "mesh_team_spawn_child",
            "description": "按指定编组行派发一个全新干净上下文的单层子会话；超并发上限时自动排队；可选独立 Git worktree",
            "inputSchema": {
                "type": "object",
                "required": ["row_id", "task"],
                "properties": {
                    "row_id": { "type": "string", "description": "编组行 ID（来自 mesh_team_list_roster）" },
                    "title": { "type": "string", "description": "简短子任务标题（显示在侧栏）" },
                    "task": { "type": "string", "description": "下发给子会话的完整任务背景与目标要求" },
                    "use_worktree": { "type": "boolean", "description": "是否在独立 Git worktree 中隔离改代码（仅父会话位于 Git 仓库时生效）" }
                }
            },
            "annotations": safe_annotations()
        },
        {
            "name": "mesh_team_send_to_child",
            "description": "向已有子会话发送续聊/追问消息（完整保留该子会话上下文）",
            "inputSchema": {
                "type": "object",
                "required": ["child_id", "message"],
                "properties": {
                    "child_id": { "type": "string" },
                    "message": { "type": "string" }
                }
            },
            "annotations": safe_annotations()
        },
        {
            "name": "mesh_team_read_child",
            "description": "读取子会话的最新正文输出、状态、待裁决请求与错误摘要",
            "inputSchema": {
                "type": "object",
                "required": ["child_id"],
                "properties": {
                    "child_id": { "type": "string" }
                }
            },
            "annotations": safe_annotations()
        },
        {
            "name": "mesh_team_stop_child",
            "description": "打断正在运行的子会话，或将其停止并归档",
            "inputSchema": {
                "type": "object",
                "required": ["child_id"],
                "properties": {
                    "child_id": { "type": "string" },
                    "archive": { "type": "boolean", "description": "是否同时归档该子会话（未合并 worktree 会保留分支仅清目录）" }
                }
            },
            "annotations": safe_annotations()
        },
        {
            "name": "mesh_team_worktree_summary",
            "description": "查看子会话隔离 Git worktree 的提交数、未提交文件列表与 diff 统计摘要",
            "inputSchema": {
                "type": "object",
                "required": ["child_id"],
                "properties": {
                    "child_id": { "type": "string" }
                }
            },
            "annotations": safe_annotations()
        },
        {
            "name": "mesh_team_worktree_merge",
            "description": "将空闲子会话的隔离 worktree 分支合并回父仓库当前分支并清理 worktree",
            "inputSchema": {
                "type": "object",
                "required": ["child_id"],
                "properties": {
                    "child_id": { "type": "string" },
                    "commit_message": { "type": "string" }
                }
            },
            "annotations": safe_annotations()
        },
        {
            "name": "mesh_team_worktree_discard",
            "description": "丢弃子会话的隔离 worktree 目录并删除对应临时分支",
            "inputSchema": {
                "type": "object",
                "required": ["child_id"],
                "properties": {
                    "child_id": { "type": "string" }
                }
            },
            "annotations": safe_annotations()
        },
        {
            "name": "mesh_team_decide_request",
            "description": "裁决子会话待处理的工具审批或提问（allow/deny/answer），或高风险上报给人（escalate）",
            "inputSchema": {
                "type": "object",
                "required": ["child_id", "request_id", "action"],
                "properties": {
                    "child_id": { "type": "string" },
                    "request_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["allow", "deny", "answer", "escalate"] },
                    "answer": { "type": "string", "description": "当 action 为 answer 时填写的回答内容" }
                }
            },
            "annotations": safe_annotations()
        }
    ])
}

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
        "silent_wake_minutes": parent.roster.silent_wake_minutes,
        "rows": rows
    }))
}

async fn handle_list_children(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
) -> Result<Value, String> {
    let all = coord
        .sessions
        .list_sessions(false, None)
        .await
        .map_err(|err| err.to_string())?;
    let state = coord.state.lock().await;
    let children: Vec<Value> = all
        .into_iter()
        .filter(|s| s.parent_id.as_deref() == Some(parent.id.as_str()))
        .map(|s| {
            let pending_reqs: Vec<Value> = state
                .pending_escalations
                .iter()
                .filter(|(_, p)| p.child_id == s.id)
                .map(|(rid, p)| json!({ "request_id": rid, "kind": p.kind, "summary": p.summary }))
                .collect();
            json!({
                "child_id": s.id,
                "title": s.title,
                "roster_row_id": s.roster_row_id,
                "provider": s.provider,
                "model": s.model,
                "status": s.status,
                "worktree_branch": s.worktree_branch,
                "pending_requests": pending_reqs,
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
    let Some(row) = parent.roster.rows.iter().find(|r| r.id == row_id) else {
        return Err(format!("编组行不存在: {row_id}"));
    };
    spawn_or_queue_child(coord, parent, row, title, task, use_worktree).await
}

async fn handle_send_to_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let child = load_owned_child(coord, parent, required_str(args, "child_id")?).await?;
    let message = required_str(args, "message")?;
    let row_id = child
        .roster_row_id
        .as_deref()
        .ok_or_else(|| "子会话缺少编组行标识".to_owned())?;
    let row = parent
        .roster
        .rows
        .iter()
        .find(|r| r.id == row_id)
        .cloned()
        .ok_or_else(|| format!("子会话所属编组行已从配置中移除: {row_id}"))?;
    send_or_queue_followup(coord, parent, &child, &row, message).await
}

async fn handle_read_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let child = load_owned_child(coord, parent, required_str(args, "child_id")?).await?;
    let detail = coord
        .sessions
        .get_session_detail(&child.id, None, Some(300))
        .await
        .map_err(|err| err.to_string())?;
    let mut last_reply = String::new();
    let mut last_error: Option<String> = None;
    let mut tool_count = 0u32;
    for env in &detail.events {
        match &env.event {
            Event::TurnStarted { .. } => {
                last_reply.clear();
                last_error = None;
                tool_count = 0;
            }
            Event::TextDelta { text } => last_reply.push_str(text),
            Event::ToolStarted { .. } => tool_count = tool_count.saturating_add(1),
            Event::TurnFinished { error, .. } => {
                last_error = error.as_ref().map(|e| e.detail.clone());
            }
            _ => {}
        }
    }
    let reply = if last_reply.chars().count() > READ_CHILD_TEXT_GUARD {
        let tail: String = last_reply
            .chars()
            .rev()
            .take(READ_CHILD_TEXT_GUARD)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        format!("…(已截断前文)\n{tail}")
    } else {
        last_reply
    };
    Ok(json!({
        "child_id": child.id,
        "title": child.title,
        "status": detail.session.status,
        "worktree_branch": detail.session.worktree_branch,
        "tool_calls": tool_count,
        "last_reply": reply,
        "last_error": last_error,
        "pending_approvals": detail.pending_approvals,
        "pending_questions": detail.pending_questions,
    }))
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
        coord
            .sessions
            .stop_and_archive_session(&child.id)
            .await
            .map_err(|err| err.to_string())?;
        if let (Some(root), Some(branch)) = (
            parent_repo_root(coord, parent).await?,
            child.worktree_branch.as_deref(),
        ) {
            let wt_dir = worktree_dir_for(&coord.data_dir, &child.id);
            let _ = coord
                .git
                .remove_worktree(&root, &wt_dir, branch, false)
                .await;
        }
        let removed = coord.state.lock().await.running_children.remove(&child.id);
        if let Some(entry) = removed {
            drain_row_queue(coord, &entry.parent_id, &entry.row_id).await;
        }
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
    let (child, root, branch, wt_dir) = resolve_child_worktree(coord, parent, args).await?;
    if matches!(
        child.status,
        SessionStatus::Running | SessionStatus::WaitingApproval | SessionStatus::Queued
    ) {
        return Err("子会话仍在运行或等待审批，请等待完成后再合并 worktree".into());
    }
    let msg = args
        .get("commit_message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let summary = coord
        .git
        .merge_worktree(&root, &wt_dir, &branch, &msg)
        .await
        .map_err(|err| err.to_string())?;
    let _ = coord.sessions.clear_worktree_branch(&child.id).await;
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
    let (child, root, branch, wt_dir) = resolve_child_worktree(coord, parent, args).await?;
    coord
        .git
        .remove_worktree(&root, &wt_dir, &branch, true)
        .await
        .map_err(|err| err.to_string())?;
    let _ = coord.sessions.clear_worktree_branch(&child.id).await;
    Ok(json!({ "status": "discarded", "child_id": child.id, "branch": branch }))
}

async fn handle_decide_request(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let child = load_owned_child(coord, parent, required_str(args, "child_id")?).await?;
    let request_id = required_str(args, "request_id")?;
    let action = required_str(args, "action")?;
    coord
        .state
        .lock()
        .await
        .pending_escalations
        .remove(&request_id);
    match action.as_str() {
        "allow" => {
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
            Ok(json!({ "status": "allowed", "request_id": request_id }))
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
            Ok(json!({ "status": "denied", "request_id": request_id }))
        }
        "answer" => {
            let answer = required_str(args, "answer")?;
            coord
                .sessions
                .respond_question_as(
                    &child.id,
                    &request_id,
                    &answer,
                    DecisionActor::ParentSession,
                )
                .await
                .map_err(|err| err.to_string())?;
            Ok(json!({ "status": "answered", "request_id": request_id }))
        }
        "escalate" => {
            let escalated = coord
                .sessions
                .escalate_request(&child.id, &request_id)
                .await
                .map_err(|err| err.to_string())?;
            Ok(json!({ "status": "escalated", "request_id": request_id, "changed": escalated }))
        }
        other => Err(format!("不支持的 action: {other}")),
    }
}

async fn load_owned_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    child_id: String,
) -> Result<Session, String> {
    let child = coord
        .sessions
        .get_session(&child_id)
        .await
        .map_err(|err| format!("子会话不存在: {err}"))?;
    if child.parent_id.as_deref() != Some(parent.id.as_str()) {
        return Err("无权操作不属于当前父会话的子会话".into());
    }
    if child.archived {
        return Err("子会话已归档".into());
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
    let branch = child
        .worktree_branch
        .clone()
        .ok_or_else(|| "该子会话未创建隔离 Git worktree".to_owned())?;
    let root = parent_repo_root(coord, parent)
        .await?
        .ok_or_else(|| "父会话当前目录不是 Git 仓库".to_owned())?;
    let wt_dir = worktree_dir_for(&coord.data_dir, &child.id);
    Ok((child, root, branch, wt_dir))
}

fn required_str(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("缺少必填参数: {key}"))
}
