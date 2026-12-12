//! 内置总控 MCP 工具业务执行分派（Schema 与白名单见 `schema.rs`）。

use std::sync::Arc;

use mesh_protocol::{CollabTurnStatus, DecisionActor, ModelInfo, ProviderKind, Session};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::sessions::{CreateChildParams, SessionError};
use crate::team::TeamCoordinator;

const DEFAULT_TITLE_CHARS: usize = 24;

/// 统一执行单个总控 MCP 工具调用，严格校验父子归属关系、单层边界与全局派工授权。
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
        return Err("父会话已归档，禁止调用内置工具".into());
    }
    if parent.parent_id.is_some() {
        return Err("子会话不能再调用总控 MCP 拉起孙会话".into());
    }
    if tool == super::HISTORY_TOOL {
        let query = serde_json::from_value(args.clone())
            .map_err(|_| "历史查阅只接受理由或原快照的翻页参数".to_owned())?;
        let page = coord
            .sessions
            .read_history(parent_id, query)
            .await
            .map_err(|e| e.to_string())?;
        return serde_json::to_string(&page).map_err(|e| e.to_string());
    }
    let result = match tool {
        "mesh_team_list_models" => handle_list_models(coord).await?,
        "mesh_team_list_children" => handle_list_children(coord, &parent).await?,
        "mesh_team_spawn_child" => handle_spawn_child(coord, &parent, args).await?,
        "mesh_team_send_to_child" => handle_send_to_child(coord, &parent, args).await?,
        "mesh_team_read_child" => handle_read_child(coord, &parent, args).await?,
        "mesh_team_stop_child" => handle_stop_child(coord, &parent, args).await?,
        "mesh_team_decide_request" => handle_decide_request(coord, &parent, args).await?,
        other => return Err(format!("未知总控工具: {other}")),
    };
    serde_json::to_string_pretty(&result).map_err(|err| err.to_string())
}

async fn handle_list_models(coord: &Arc<TeamCoordinator>) -> Result<Value, String> {
    let allowed = coord
        .sessions
        .delegated_models()
        .await
        .map_err(|err| err.to_string())?;
    coord.sync_delegation_flag(!allowed.is_empty());
    if allowed.is_empty() {
        return Err("未开启全局协作派工授权，禁止调度子会话".into());
    }
    let mut models = Vec::new();
    for (provider, list) in allowed {
        for info in list {
            models.push(json!({
                "provider": provider,
                "model": info.id,
                "label": info.label,
                "efforts": info.efforts,
                "default_effort": info.default_effort,
                "supports_fast": info.supports_fast,
                "supports_thinking": info.supports_thinking,
                "default_thinking": info.default_thinking,
                "context_tiers": info.context_tiers,
                "default_context_tier": info.default_context_tier,
            }));
        }
    }
    Ok(json!({ "models": models }))
}

async fn handle_list_children(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
) -> Result<Value, String> {
    let allowed = coord
        .sessions
        .delegated_models()
        .await
        .map_err(|err| err.to_string())?;
    coord.sync_delegation_flag(!allowed.is_empty());
    let children = coord
        .sessions
        .list_collab_children(&parent.id)
        .await
        .map_err(|err| err.to_string())?;
    if allowed.is_empty() && children.is_empty() {
        return Err("未开启全局协作派工授权，禁止调度子会话".into());
    }
    let pending_map = coord.pending_questions.lock().await;
    let items: Vec<Value> = children
        .into_iter()
        .map(|child| {
            let pending_questions: Vec<Value> = if child.detached {
                Vec::new()
            } else {
                pending_map
                    .iter()
                    .filter(|(_, item)| {
                        item.parent_id == parent.id && item.child_id == child.child_id
                    })
                    .map(|(req_id, item)| {
                        json!({
                            "request_id": req_id,
                            "prompt": item.prompt,
                        })
                    })
                    .collect()
            };
            let unhandled_count = child
                .turns
                .iter()
                .filter(|t| {
                    t.handled_at.is_none()
                        && matches!(t.status, CollabTurnStatus::Done | CollabTurnStatus::Error)
                })
                .count();
            let turns: Vec<Value> = child
                .turns
                .into_iter()
                .map(|t| {
                    json!({
                        "turn_id": t.turn_id,
                        "round": t.round,
                        "status": t.status,
                        "handled": t.handled_at.is_some(),
                        "error": t.error,
                        "created_at": t.created_at,
                        "finished_at": t.finished_at,
                    })
                })
                .collect();
            json!({
                "child_id": child.child_id,
                "title": child.title,
                "provider": child.provider,
                "model": child.model,
                "status": child.status,
                "detached": child.detached,
                "archived": child.archived,
                "unhandled_count": unhandled_count,
                "turns": turns,
                "pending_questions": pending_questions,
            })
        })
        .collect();
    Ok(json!({ "children": items }))
}

async fn handle_spawn_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let provider_str = required_str(args, "provider")?;
    let provider: ProviderKind =
        serde_json::from_value(Value::String(provider_str.to_ascii_lowercase()))
            .map_err(|_| format!("不支持的厂商标识: {provider_str}"))?;
    let model = required_str(args, "model")?;
    let task = required_str(args, "task")?;

    let allowed = coord
        .sessions
        .delegated_models()
        .await
        .map_err(|err| err.to_string())?;
    coord.sync_delegation_flag(!allowed.is_empty());
    let model_info = allowed
        .get(&provider)
        .and_then(|list| list.iter().find(|m| m.id == model))
        .cloned()
        .ok_or_else(|| {
            format!(
                "模型 {}:{} 未获全局派工授权或当前不可用",
                provider.as_str(),
                model
            )
        })?;

    let cwd = match optional_str(args, "cwd") {
        Some(dir) => {
            coord
                .sessions
                .validate_project_dir(dir)
                .await
                .map_err(|err| err.to_string())?;
            Some(dir.to_owned())
        }
        None => parent.cwd.clone(),
    };

    let (effort, fast, thinking, context_tier) = normalize_spawn_options(
        &model_info,
        optional_str(args, "effort").map(str::to_owned),
        args.get("fast").and_then(Value::as_bool).unwrap_or(false),
        args.get("thinking")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        optional_str(args, "context_tier").map(str::to_owned),
    );
    let title = optional_str(args, "title")
        .map(str::to_owned)
        .unwrap_or_else(|| default_child_title(task));

    let child_id = Uuid::new_v4().to_string();
    let child = coord
        .sessions
        .create_child_session(CreateChildParams {
            id: child_id,
            parent_id: parent.id.clone(),
            roster_row_id: String::new(),
            title,
            provider,
            model: model_info.id,
            effort,
            fast,
            thinking,
            context_tier,
            cwd,
            worktree_branch: None,
            worktree_base_branch: None,
            permission: parent.permission,
        })
        .await
        .map_err(|err| err.to_string())?;

    let turn = coord
        .sessions
        .dispatch_collab_turn(&parent.id, &child.id, Uuid::new_v4(), task)
        .await
        .map_err(map_dispatch_error)?;

    Ok(json!({
        "status": "dispatched",
        "child_id": child.id,
        "turn_id": turn.turn_id,
        "round": turn.round,
        "title": child.title,
        "provider": child.provider,
        "model": child.model,
        "cwd": child.cwd,
    }))
}

async fn handle_send_to_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let child_id = required_str(args, "child_id")?;
    let message = required_str(args, "message")?;
    let turn = coord
        .sessions
        .dispatch_collab_turn(&parent.id, child_id, Uuid::new_v4(), message)
        .await
        .map_err(map_dispatch_error)?;
    Ok(json!({
        "status": "dispatched",
        "child_id": turn.child_id,
        "turn_id": turn.turn_id,
        "round": turn.round,
    }))
}

async fn handle_read_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let child_id = required_str(args, "child_id")?;
    let turn_id = optional_str(args, "turn_id");
    let max_chars = args
        .get("max_chars")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let output = coord
        .sessions
        .read_collab_turn(&parent.id, child_id, turn_id, max_chars)
        .await
        .map_err(|err| err.to_string())?;

    let mut handled = output.turn.handled_at.is_some();
    if !handled && output.turn.status != CollabTurnStatus::Running {
        coord
            .sessions
            .mark_collab_turns_handled(&parent.id, std::slice::from_ref(&output.turn.turn_id))
            .await
            .map_err(|err| err.to_string())?;
        handled = true;
    }

    let pending_questions: Vec<Value> = if output.detached {
        Vec::new()
    } else {
        coord
            .pending_questions
            .lock()
            .await
            .iter()
            .filter(|(_, item)| item.parent_id == parent.id && item.child_id == child_id)
            .map(|(req_id, item)| {
                json!({
                    "request_id": req_id,
                    "prompt": item.prompt,
                })
            })
            .collect()
    };

    Ok(json!({
        "child_id": output.turn.child_id,
        "turn_id": output.turn.turn_id,
        "round": output.turn.round,
        "status": output.turn.status,
        "detached": output.detached,
        "handled": handled,
        "text": output.text,
        "truncated": output.truncated,
        "error": output.error,
        "pending_questions": pending_questions,
    }))
}

async fn handle_stop_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let child = load_owned_child(coord, parent, required_str(args, "child_id")?).await?;
    if child.archived {
        return Err("子会话已归档，无法停止".into());
    }
    coord
        .sessions
        .interrupt_session(&child.id)
        .await
        .map_err(|err| err.to_string())?;
    Ok(json!({
        "status": "interrupt_requested",
        "child_id": child.id,
    }))
}

async fn handle_decide_request(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let child = load_owned_child(coord, parent, required_str(args, "child_id")?).await?;
    if child.archived {
        return Err("子会话已归档，无法处理提问".into());
    }
    let request_id = required_str(args, "request_id")?.to_owned();
    let action = required_str(args, "action")?;
    // 严格在校验与执行成功后再移除超时升级记录，避免错误调用提前撤销自动上报定时器。
    let reply = match action {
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
        "allow" | "deny" => {
            return Err(
                "父会话无权审批子会话工具权限，仅可回答普通提问（answer）或上报给人（escalate）"
                    .into(),
            );
        }
        other => {
            return Err(format!(
                "不支持的 action: {other}，仅支持 answer 或 escalate"
            ));
        }
    };
    coord.pending_questions.lock().await.remove(&request_id);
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

fn map_dispatch_error(err: SessionError) -> String {
    match err {
        SessionError::Busy => {
            "子会话当前正忙，无法并发派发新轮次，请等待其完成或停止后再派发".into()
        }
        other => other.to_string(),
    }
}

fn normalize_spawn_options(
    info: &ModelInfo,
    effort: Option<String>,
    fast: bool,
    thinking: bool,
    context_tier: Option<String>,
) -> (Option<String>, bool, bool, Option<String>) {
    let norm_effort = if info.efforts.is_empty() {
        None
    } else if let Some(eff) = effort.filter(|e| info.efforts.iter().any(|x| x == e)) {
        Some(eff)
    } else {
        info.default_effort.clone()
    };
    let norm_fast = if info.supports_fast { fast } else { false };
    let norm_thinking = if info.supports_thinking {
        thinking
    } else {
        false
    };
    let norm_tier = if info.context_tiers.is_empty() {
        None
    } else if let Some(tier) = context_tier
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| info.context_tiers.iter().any(|x| x.eq_ignore_ascii_case(t)))
    {
        Some(tier)
    } else {
        info.default_context_tier.clone()
    };
    (norm_effort, norm_fast, norm_thinking, norm_tier)
}

fn default_child_title(task: &str) -> String {
    let single_line: String = task.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (idx, ch) in single_line.chars().enumerate() {
        if idx >= DEFAULT_TITLE_CHARS {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "协作任务".into()
    } else {
        out
    }
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    optional_str(args, key).ok_or_else(|| format!("缺少必填字符串参数: {key}"))
}

fn optional_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}
