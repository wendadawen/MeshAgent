//! 内置协作 MCP 工具业务执行分派（Schema 与白名单见 `schema.rs`）。

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use mesh_protocol::{CollabTurnStatus, ModelInfo, PermissionMode, ProviderKind, Session};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::sessions::{CreateChildParams, SessionError, normalize_model_options};
use crate::team::events_wake::key;
use crate::team::payload_cap::{
    MAX_TOOL_JSON_BYTES, bound_list_children_payload, bound_read_child_payload,
};
use crate::team::prompts::format_question_wake_prompt;
use crate::team::validate::{
    ChildOrphanGuard, archive_failed_child, optional_strict_bool, optional_strict_str,
    reject_system_dir, required_strict_str, strip_forbidden_text_chars, truncate_json_escaped_tail,
    validate_explicit_title, validate_model_option_choices, validate_text_len,
};
use crate::team::{TeamCoordinator, compact_inline};
use crate::workspace::bg_tasks::guard::{
    DEFAULT_MCP_OUTPUT_MAX_BYTES, validate_request_id, with_next_hint,
};

use crate::workspace::loopback_mcp::{BridgeReply, BridgeResponse};
const DEFAULT_TITLE_CHARS: usize = 24;
/// `mesh_team_list_children` 每个子会话最多返回的最近轮次数（更早的只计入 `total_turns`）。
const LIST_CHILD_RECENT_TURNS: usize = 20;

/// 统一执行单个协作 MCP 工具调用，严格校验父子归属关系、单层边界与全局派工授权。
pub(super) async fn prepare_tool(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    tool: &str,
    args: &Value,
) -> Result<BridgeReply, String> {
    if coord.is_stopping() {
        return Err("协作服务正在关闭，拒绝工具调用".into());
    }
    let parent = coord
        .sessions
        .get_session(parent_id)
        .await
        .map_err(|err| format!("父会话不存在: {err}"))?;
    if parent.archived {
        return Err("父会话已归档，禁止调用内置工具".into());
    }
    if parent.parent_id.is_some() {
        return Err("子会话不能再调用协作 MCP 拉起孙会话".into());
    }
    let mut delivered = None;
    let mut result = match tool {
        "mesh_team_list_models" => handle_list_models(coord).await?,
        "mesh_team_list_children" => handle_list_children(coord, &parent).await?,
        "mesh_team_spawn_child" => handle_spawn_child(coord, &parent, args).await?,
        "mesh_team_send_to_child" => handle_send_to_child(coord, &parent, args).await?,
        "mesh_team_read_child" => {
            let (body, receipt) = handle_read_child(coord, &parent, args).await?;
            if let Some(id) = receipt {
                let sessions = Arc::clone(&coord.sessions);
                delivered = Some(Box::pin(async move {
                    if let Err(err) = sessions.mark_collab_turns_handled(&parent.id, &[id]).await {
                        tracing::warn!("确认协作读取失败：{err}");
                    }
                })
                    as futures_util::future::BoxFuture<'static, ()>);
            }
            body
        }
        "mesh_team_stop_child" => handle_stop_child(coord, &parent, args).await?,
        "mesh_team_decide_request" => handle_decide_request(coord, &parent, args).await?,
        other => return Err(format!("未知协作工具: {other}")),
    };
    // 不能插话的父会话，在下一次工具返回时看到还没交给它的提问；持锁到确认送达，避免同时插话。
    let wake = if coord.snapshot_question_keys().is_empty() {
        None
    } else {
        let lock = coord.parent_wake_locks.get_or_create(parent_id);
        Some(lock.lock_owned().await)
    };
    let mut notices = Vec::new();
    let mut keys = Vec::new();
    if wake.is_some() {
        for item in coord
            .sessions
            .list_collab_pending_questions(Some(parent_id))
            .await
        {
            let key = key(&item);
            if item.answerable && coord.question(&key).is_some_and(|q| q.awaiting_delivery()) {
                notices.push(format_question_wake_prompt(&item));
                keys.push(key);
            }
        }
    }
    if !keys.is_empty()
        && let Some(body) = result.as_object_mut()
    {
        body.insert("notice".into(), notices.join("\n\n").into());
        let coord = Arc::clone(coord);
        let receipt = delivered.take();
        delivered = Some(Box::pin(async move {
            let _wake = wake;
            if let Some(receipt) = receipt {
                receipt.await;
            }
            for key in keys {
                coord.mark_delivered(&key).await;
            }
        }) as futures_util::future::BoxFuture<'static, ()>);
    }
    let text = serde_json::to_string_pretty(&result).map_err(|err| err.to_string())?;
    Ok(BridgeReply {
        response: BridgeResponse { ok: true, text },
        delivered,
    })
}

/// 查询当前全局授权并可用的厂商模型表，并按结果同步协调器的授权标志。
async fn authorized_models(
    coord: &Arc<TeamCoordinator>,
) -> Result<BTreeMap<ProviderKind, Vec<ModelInfo>>, String> {
    let allowed = coord
        .sessions
        .delegated_models()
        .await
        .map_err(|err| err.to_string())?;
    coord.sync_delegation_flag(!allowed.is_empty());
    Ok(allowed)
}

async fn handle_list_models(coord: &Arc<TeamCoordinator>) -> Result<Value, String> {
    let allowed = authorized_models(coord).await?;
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
    let allowed = authorized_models(coord).await?;
    let children = coord
        .sessions
        .list_collab_children(&parent.id)
        .await
        .map_err(|err| err.to_string())?;
    if allowed.is_empty() && children.is_empty() {
        return Err("未开启全局协作派工授权，禁止调度子会话".into());
    }
    let mut questions_by_child: HashMap<String, Vec<Value>> = HashMap::new();
    for q in coord
        .sessions
        .list_collab_pending_questions(Some(&parent.id))
        .await
    {
        questions_by_child
            .entry(q.child_id)
            .or_default()
            .push(json!({
                "request_id": q.request_id,
                "prompt": q.prompt,
            }));
    }
    let items: Vec<Value> = children
        .into_iter()
        .map(|mut child| {
            let pending_questions: Vec<Value> = if child.archived {
                Vec::new()
            } else {
                questions_by_child
                    .remove(&child.child_id)
                    .unwrap_or_default()
            };
            let unhandled_count = child
                .turns
                .iter()
                .filter(|t| {
                    t.handled_at.is_none()
                        && matches!(t.status, CollabTurnStatus::Done | CollabTurnStatus::Error)
                })
                .count();
            let total_turns = child.turns.len();
            child.turns.sort_by_key(|t| t.round);
            let recent_from = total_turns.saturating_sub(LIST_CHILD_RECENT_TURNS);
            let turns: Vec<Value> = child
                .turns
                .into_iter()
                .skip(recent_from)
                .map(|t| {
                    json!({
                        "turn_id": t.turn_id,
                        "round": t.round,
                        "status": t.status,
                        "handled": t.handled_at.is_some(),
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
                "archived": child.archived,
                "active_bg_tasks": child.active_bg_tasks,
                "unhandled_count": unhandled_count,
                "total_turns": total_turns,
                "turns": turns,
                "pending_questions": pending_questions,
            })
        })
        .collect();
    Ok(bound_list_children_payload(items, MAX_TOOL_JSON_BYTES))
}

async fn handle_spawn_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let provider_str = required_strict_str(args, "provider")?;
    let provider: ProviderKind =
        serde_json::from_value(Value::String(provider_str.to_ascii_lowercase()))
            .map_err(|_| format!("不支持的厂商标识: {provider_str}"))?;
    let model = required_strict_str(args, "model")?;
    let task = required_strict_str(args, "task")?;
    validate_text_len("task", task)?;
    let permission =
        resolve_child_permission(parent.permission, optional_strict_str(args, "permission")?)?;
    let req_id = validate_request_id(optional_strict_str(args, "client_request_id")?)?;

    // 先校验全局模型授权，杜绝撤权后经旧 client_request_id 缓存绕过授权。
    let allowed = authorized_models(coord).await?;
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

    let cwd = match optional_strict_str(args, "cwd")? {
        Some(dir) => {
            let candidate = Path::new(dir);
            let resolved = if candidate.is_relative() {
                if let Some(parent_cwd) = parent.cwd.as_deref().filter(|s| !s.trim().is_empty()) {
                    Path::new(parent_cwd).join(candidate)
                } else {
                    return Err("无项目父会话不能使用相对工作目录，请传入绝对路径".into());
                }
            } else {
                candidate.to_path_buf()
            };
            let canonical = coord
                .sessions
                .validate_project_dir(&resolved.to_string_lossy())
                .await
                .map_err(|err| err.to_string())?;
            // 规范化后拦截系统敏感目录（含指向敏感目录的软链）。
            reject_system_dir(Path::new(&canonical))?;
            Some(canonical)
        }
        None => parent.cwd.clone(),
    };

    let raw_effort = optional_strict_str(args, "effort")?;
    let raw_fast = optional_strict_bool(args, "fast")?;
    let raw_thinking = optional_strict_bool(args, "thinking")?;
    let raw_context_tier = optional_strict_str(args, "context_tier")?;
    validate_model_option_choices(&model_info, raw_effort, raw_context_tier)?;
    let (effort, fast, thinking, context_tier) = normalize_model_options(
        &model_info,
        raw_effort.map(str::to_owned),
        raw_fast.unwrap_or(false),
        raw_thinking.unwrap_or(model_info.default_thinking),
        raw_context_tier.map(str::to_owned),
        true,
    );
    let title = match optional_strict_str(args, "title")? {
        Some(raw) => validate_explicit_title(raw)?,
        None => default_child_title(task),
    };

    // 原子占位 + 原始参数指纹校验：防止并发重试重复建子会话，也防止同键不同原始参数静默去重。
    let dedup_guard = if let Some(id) = req_id {
        let fingerprint = json!({
            "provider": provider,
            "model": model_info.id,
            "task": task,
            "cwd": cwd,
            "permission": permission,
            "effort": raw_effort,
            "fast": raw_fast,
            "thinking": raw_thinking,
            "context_tier": raw_context_tier,
            "title": title,
        })
        .to_string();
        match coord.dedup.reserve(&parent.id, id, &fingerprint).await? {
            Ok(guard) => Some(guard),
            Err(cached) => return Ok(cached),
        }
    } else {
        None
    };

    let child_id = Uuid::new_v4().to_string();
    let slot = coord
        .sessions
        .reserve_dispatch_slot(&parent.id, &child_id)
        .await
        .map_err(map_dispatch_error)?;
    // 落盘前复核父会话最新权限与归档状态，收窄并发降级 TOCTOU 窗口。
    let latest_parent = coord
        .sessions
        .get_session(&parent.id)
        .await
        .map_err(|err| format!("父会话不存在: {err}"))?;
    if latest_parent.archived {
        return Err("父会话已归档，禁止创建子会话".into());
    }
    if latest_parent.permission == PermissionMode::Ask && permission == PermissionMode::Auto {
        return Err("子会话权限不能高于父会话（当前父会话已降级为 ask）".into());
    }
    let child = coord
        .sessions
        .create_child_session(CreateChildParams {
            id: child_id,
            parent_id: parent.id.clone(),
            title,
            provider,
            model: model_info.id,
            effort,
            fast,
            thinking,
            context_tier,
            cwd,
            permission,
        })
        .await
        .map_err(|err| err.to_string())?;
    let mut orphan_guard =
        ChildOrphanGuard::new(Arc::clone(coord), parent.id.clone(), child.id.clone());

    // 落盘后再复核一次：若并发降级落在 create_child_session 窗口内，立即作废归档并拒绝。
    if let Ok(after_parent) = coord.sessions.get_session(&parent.id).await
        && (after_parent.archived
            || (after_parent.permission == PermissionMode::Ask
                && permission == PermissionMode::Auto))
    {
        orphan_guard.disarm();
        archive_failed_child(coord, &parent.id, &child.id).await;
        return Err("父会话权限已变更或已归档，无法继续派工".into());
    }

    let turn = match coord.sessions.dispatch_spawn(slot, task).await {
        Ok(turn) => {
            orphan_guard.disarm();
            turn
        }
        Err(err) => {
            orphan_guard.disarm();
            archive_failed_child(coord, &parent.id, &child.id).await;
            return Err(format!(
                "{}（child_id: {}）",
                map_dispatch_error(err),
                child.id
            ));
        }
    };

    let payload = with_next_hint(json!({
        "status": "dispatched",
        "child_id": child.id,
        "turn_id": turn.turn_id,
        "round": turn.round,
        "title": child.title,
        "provider": child.provider,
        "model": child.model,
        "cwd": child.cwd,
        "permission": child.permission,
    }));
    if let Some(guard) = dedup_guard {
        guard.complete(payload.clone());
    }
    Ok(payload)
}

async fn verify_owned_active_child(
    coord: &TeamCoordinator,
    parent_id: &str,
    child_id: &str,
) -> Result<(), String> {
    let child = coord
        .sessions
        .get_session(child_id)
        .await
        .map_err(|err| err.to_string())?;
    if child.parent_id.as_deref() != Some(parent_id) {
        return Err("子会话不存在或不属于当前父会话".into());
    }
    if child.archived {
        return Err("子会话已归档，禁止继续操作".into());
    }
    Ok(())
}

async fn handle_send_to_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let child_id = required_strict_str(args, "child_id")?;
    let message = required_strict_str(args, "message")?;
    validate_text_len("message", message)?;
    // 先校验归属与未归档状态再占槽，杜绝伪造/他父 child_id 占槽并遮蔽越权报错。
    verify_owned_active_child(coord, &parent.id, child_id).await?;

    let turn = coord
        .sessions
        .dispatch_collab_turn(&parent.id, child_id, Uuid::new_v4(), message)
        .await
        .map_err(map_dispatch_error)?;
    Ok(with_next_hint(json!({
        "status": "dispatched",
        "child_id": turn.child_id,
        "turn_id": turn.turn_id,
        "round": turn.round,
    })))
}

async fn handle_read_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<(Value, Option<String>), String> {
    let child_id = required_strict_str(args, "child_id")?;
    let turn_id = optional_strict_str(args, "turn_id")?;
    let max_chars = optional_positive_usize(args, "max_chars")?;
    let max_bytes = optional_positive_usize(args, "max_bytes")?
        .map(|n| n.min(DEFAULT_MCP_OUTPUT_MAX_BYTES))
        .unwrap_or(DEFAULT_MCP_OUTPUT_MAX_BYTES);
    let output = coord
        .sessions
        .read_collab_turn(&parent.id, child_id, turn_id, max_chars)
        .await
        .map_err(|err| err.to_string())?;
    // 按 JSON 转义后字节数保留尾部结论，防止控制符 6× 膨胀绕过 max_bytes。
    let (bounded_text, byte_truncated) = truncate_json_escaped_tail(&output.text, max_bytes);

    let handled = output.turn.handled_at.is_some();
    let has_readable_body = output.text.is_empty() || !bounded_text.is_empty();
    let receipt =
        (!handled && output.turn.status != CollabTurnStatus::Running && has_readable_body)
            .then(|| output.turn.turn_id.clone());
    let handled = handled || receipt.is_some();

    let pending_questions: Vec<Value> = coord
        .sessions
        .list_collab_pending_questions_for_child(child_id)
        .await
        .into_iter()
        .filter(|q| q.parent_id == parent.id)
        .map(|q| {
            json!({
                "request_id": q.request_id,
                "prompt": q.prompt,
            })
        })
        .collect();

    Ok((
        bound_read_child_payload(
            json!({
                "child_id": output.turn.child_id,
                "turn_id": output.turn.turn_id,
                "round": output.turn.round,
                "status": output.turn.status,
                "handled": handled,
                "text": bounded_text,
                "truncated": output.truncated || byte_truncated,
                "error": output.error,
                "pending_questions": pending_questions,
            }),
            MAX_TOOL_JSON_BYTES,
        ),
        receipt,
    ))
}

async fn handle_stop_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let child_id = required_strict_str(args, "child_id")?;
    match coord
        .sessions
        .interrupt_owned_child(&parent.id, child_id)
        .await
    {
        Ok(()) => Ok(json!({
            "status": "interrupt_requested",
            "child_id": child_id,
        })),
        // 子会话归属与归档校验已在 `interrupt_owned_child` 中先行完成，仅对已空闲态按幂等返回。
        Err(SessionError::Idle) => Ok(json!({
            "status": "idle",
            "child_id": child_id,
        })),
        Err(err) => Err(err.to_string()),
    }
}

async fn handle_decide_request(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    args: &Value,
) -> Result<Value, String> {
    let child_id = required_strict_str(args, "child_id")?;
    let request_id = required_strict_str(args, "request_id")?.to_owned();
    verify_owned_active_child(coord, &parent.id, child_id).await?;
    if let Some(raw) = args.get("answer").filter(|v| v.is_array()) {
        let answers: Vec<mesh_protocol::QuestionAnswer> = serde_json::from_value(raw.clone())
            .map_err(|_| "请按题目标识提交选项和文字".to_owned())?;
        coord
            .sessions
            .respond_question_items(child_id, &request_id, &answers, Some(&parent.id))
            .await
    } else {
        let answer = required_strict_str(args, "answer")?;
        validate_text_len("answer", answer)?;
        coord
            .sessions
            .respond_owned_child_question(&parent.id, child_id, &request_id, answer)
            .await
    }
    .map_err(|err| err.to_string())?;
    coord.mark_parent_answered(child_id, &request_id).await;
    Ok(json!({ "status": "answered", "request_id": request_id }))
}

fn map_dispatch_error(err: SessionError) -> String {
    match err {
        SessionError::Busy => {
            "子会话当前正忙，无法并发派发新轮次，请等待其完成或停止后再派发".into()
        }
        other => other.to_string(),
    }
}

fn resolve_child_permission(
    parent: PermissionMode,
    requested: Option<&str>,
) -> Result<PermissionMode, String> {
    let Some(raw) = requested else {
        return Ok(parent);
    };
    let mode = match raw.to_ascii_lowercase().as_str() {
        "ask" => PermissionMode::Ask,
        "auto" => PermissionMode::Auto,
        other => {
            return Err(format!(
                "不支持的 permission: {other}（仅允许 auto 或 ask）"
            ));
        }
    };
    if parent == PermissionMode::Ask && mode == PermissionMode::Auto {
        return Err("子会话权限不能高于父会话（当前父会话为 ask，仅允许创建 ask 子会话）".into());
    }
    Ok(mode)
}

fn default_child_title(task: &str) -> String {
    let cleaned = strip_forbidden_text_chars(task);
    let out = compact_inline(&cleaned, DEFAULT_TITLE_CHARS);
    if out.is_empty() {
        "协作任务".into()
    } else {
        out
    }
}

fn optional_positive_usize(args: &Value, key: &str) -> Result<Option<usize>, String> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(n) = val.as_u64().filter(|&n| n >= 1) else {
        return Err(format!("参数 {key} 必须为 >= 1 的正整数"));
    };
    Ok(Some(usize::try_from(n).unwrap_or(usize::MAX)))
}
