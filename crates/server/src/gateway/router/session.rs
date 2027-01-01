//! 会话与协作 RPC 路由：全部写操作统一走脱钩执行与幂等保护，断连不打断落盘与广播。

use std::sync::Arc;

#[path = "session_validate.rs"]
pub(super) mod validate;

use mesh_protocol::{
    ApprovalDecision, ErrorCode, ErrorPayload, HubScope, ImageAttachment, ModelPref,
    ModelSelection, PermissionMode, ProviderKind, Reply, Session,
};

use super::{notify_hub, require_active_session, validate_id};
use crate::gateway::idempotency::{
    idem_fingerprint, idem_key, join_detached, run_detached, run_detached_idempotent,
};
use crate::gateway::{AppState, workspace};
use crate::sessions::{CreateSessionParams, SwitchAgentParams};
use validate::{
    MAX_MESSAGE_TEXT_BYTES, validate_and_normalize_images, validate_child_delegated_model,
    validate_session_title,
};

const DEFAULT_COLLAB_TURN_EVENTS_LIMIT: u32 = 200;
/// 严格小于会话层单页上限（500），保证 `page_limit + 1` 探针能准确计算 `has_more`。
const MAX_COLLAB_TURN_EVENTS_PAGE_LIMIT: u32 = 499;
/// `ReorderPinnedSessions` 入站数组上限，防海量重复短 ID 触发内存与校验放大。
const MAX_REORDER_PINNED_SESSIONS: usize = 1024;

pub(super) type CreateExtras = (
    Option<String>,
    Option<String>,
    Option<PermissionMode>,
    Option<String>,
);
pub(super) type ModelOpts = (Option<String>, Option<bool>, Option<bool>, Option<String>);

/// 单会话脱钩写操作，统一收口为 `run_detached`，断连不中断落盘与广播。
pub(super) enum SessionOp {
    PromoteQueue(String),
    CancelQueue(String),
    UpdateQueue(String, String),
    ResumeQueue,
    Interrupt(bool),
    RespondApproval(String, ApprovalDecision, Option<String>),
    RespondQuestion(String, Vec<mesh_protocol::QuestionAnswer>),
    SetPermission(PermissionMode),
    Rename(String),
    Pin(bool),
    MarkRead(i64),
    Compact,
    Wake,
    Sleep,
}

pub(super) async fn list_sessions(
    state: &AppState,
    include_archived: bool,
    query: Option<String>,
) -> Result<Reply, ErrorPayload> {
    let sessions = state
        .sessions
        .list_sessions(include_archived, query.as_deref())
        .await?;
    Ok(Reply::Sessions { sessions })
}

pub(super) async fn search_sessions(
    state: &AppState,
    query: String,
    include_archived: bool,
    limit: Option<u32>,
) -> Result<Reply, ErrorPayload> {
    let hits = state
        .sessions
        .search_sessions(&query, include_archived, limit)
        .await?;
    Ok(Reply::SearchSessions { hits })
}

pub(super) async fn create_session(
    state: &Arc<AppState>,
    link_id: &str,
    provider: ProviderKind,
    selection: ModelSelection,
    extras: CreateExtras,
) -> Result<Reply, ErrorPayload> {
    let (cwd, title, permission, idempotency_key) = extras;
    if let Some(ref raw_title) = title {
        validate_session_title(raw_title)?;
    }
    let key = idem_key(idempotency_key.as_deref(), &format!("create:{link_id}"))?;
    let fp = if key.is_some() {
        idem_fingerprint(&("create", provider, &selection, &cwd, &title, permission))?
    } else {
        String::new()
    };
    let link_id = link_id.to_owned();
    run_detached_idempotent(state, key, fp, |s| async move {
        s.auth.link(&link_id).await?;
        let session = s
            .sessions
            .create_session(CreateSessionParams {
                provider,
                model: selection.model,
                effort: selection.effort,
                fast: selection.fast,
                thinking: selection.thinking,
                context_tier: selection.context_tier,
                cwd,
                title,
                permission,
            })
            .await?;
        remember_session_model(&s, &session).await;
        Ok(Reply::Session(Box::new(session)))
    })
    .await
}

pub(super) async fn switch_session_agent(
    state: &Arc<AppState>,
    link_id: &str,
    session_id: String,
    provider: ProviderKind,
    selection: ModelSelection,
) -> Result<Reply, ErrorPayload> {
    let session_id = validate_id(&session_id, "会话 ID")?.to_owned();
    let existing = state.sessions.get_session(&session_id).await?;
    validate_child_delegated_model(state, &existing, provider, selection.model.as_deref()).await?;
    let link_id = link_id.to_owned();
    run_detached(state, |s| async move {
        s.auth.link(&link_id).await?;
        let session = s
            .sessions
            .switch_session_agent(SwitchAgentParams {
                session_id,
                provider,
                model: selection.model,
                effort: selection.effort,
                fast: selection.fast,
                thinking: selection.thinking,
                context_tier: selection.context_tier,
            })
            .await?;
        if session.parent_id.is_none() {
            remember_session_model(&s, &session).await;
        }
        Ok(Reply::Session(Box::new(session)))
    })
    .await
}

pub(super) async fn list_pending(state: &AppState) -> Result<Reply, ErrorPayload> {
    let (approvals, questions, active_turns) = state.sessions.list_pending().await;
    Ok(Reply::Pending {
        active_turns: (!active_turns.is_empty()).then_some(active_turns),
        approvals,
        questions,
    })
}

async fn attach_collab_bg_tasks(
    bg_tasks: &crate::workspace::bg_tasks::BackgroundTaskManager,
    collab: &mut [mesh_protocol::CollabChild],
) {
    let ids: Vec<String> = collab
        .iter()
        .filter(|child| !child.archived)
        .map(|child| child.child_id.clone())
        .collect();
    if ids.is_empty() {
        return;
    }
    let counts = bg_tasks.active_task_counts_for_sessions(&ids).await;
    for child in collab.iter_mut() {
        child.active_bg_tasks = if child.archived {
            0
        } else {
            counts.get(&child.child_id).copied().unwrap_or(0)
        };
    }
}

pub(super) async fn get_collab_snapshot(
    state: &AppState,
    parent_id: String,
) -> Result<Reply, ErrorPayload> {
    let parent_id = validate_id(&parent_id, "父会话 ID")?;
    let mut collab = state.sessions.list_collab_children(parent_id).await?;
    attach_collab_bg_tasks(&state.bg_tasks, &mut collab).await;
    Ok(Reply::CollabSnapshot { collab })
}

pub(super) async fn get_session(
    state: &AppState,
    session_id: String,
    limit: Option<u32>,
) -> Result<Reply, ErrorPayload> {
    let session_id = validate_id(&session_id, "会话 ID")?;
    let detail = state.sessions.get_session_detail(session_id, limit).await?;
    let mut collab = if detail.session.parent_id.is_none() {
        state.sessions.list_collab_children(session_id).await?
    } else {
        Vec::new()
    };
    if !collab.is_empty() {
        attach_collab_bg_tasks(&state.bg_tasks, &mut collab).await;
    }
    Ok(Reply::SessionDetail {
        session: Box::new(detail.session),
        events: detail.events,
        has_more: detail.has_more,
        queue: detail.queue,
        queue_held: detail.queue_held,
        pending_approvals: detail.pending_approvals,
        pending_questions: detail.pending_questions,
        stats: detail.stats,
        collab,
    })
}

pub(super) async fn get_session_history(
    state: &AppState,
    session_id: String,
    before_seq: u64,
    limit: Option<u32>,
) -> Result<Reply, ErrorPayload> {
    let session_id = validate_id(&session_id, "会话 ID")?;
    let (events, has_more) = state
        .sessions
        .get_session_history(session_id, before_seq, limit)
        .await?;
    Ok(Reply::SessionHistoryPage { events, has_more })
}

pub(super) async fn send_message(
    state: &Arc<AppState>,
    link_id: &str,
    session_id: String,
    text: String,
    mut images: Vec<ImageAttachment>,
    opts: (bool, Option<String>),
) -> Result<Reply, ErrorPayload> {
    let session_id = validate_id(&session_id, "会话 ID")?.to_owned();
    if text.len() > MAX_MESSAGE_TEXT_BYTES {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "消息正文超过单条消息大小上限",
        ));
    }
    validate_and_normalize_images(&mut images)?;
    if text.trim().is_empty() && images.is_empty() {
        return Err(ErrorPayload::new(ErrorCode::InvalidInput, "消息不能为空"));
    }
    let (steer, idempotency_key) = opts;
    let key = idem_key(
        idempotency_key.as_deref(),
        &format!("send:{link_id}:{session_id}"),
    )?;
    let fp = if key.is_some() {
        idem_fingerprint(&("send", &session_id, &text, &images, steer))?
    } else {
        String::new()
    };
    let link_id = link_id.to_owned();
    run_detached_idempotent(state, key, fp, |s| async move {
        s.auth.link(&link_id).await?;
        let (queued, queue_id) = s
            .sessions
            .send_message(&session_id, &text, images, steer)
            .await?;
        Ok(Reply::MessageAccepted { queued, queue_id })
    })
    .await
}

pub(super) async fn run_op(
    state: &Arc<AppState>,
    link_id: &str,
    session_id: String,
    mut op: SessionOp,
) -> Result<Reply, ErrorPayload> {
    let session_id = validate_id(&session_id, "会话 ID")?.to_owned();
    match &mut op {
        SessionOp::CancelQueue(qid) | SessionOp::PromoteQueue(qid) => {
            *qid = validate_id(qid, "排队消息 ID")?.to_owned();
        }
        SessionOp::UpdateQueue(qid, text) => {
            *qid = validate_id(qid, "排队消息 ID")?.to_owned();
            if text.len() > MAX_MESSAGE_TEXT_BYTES {
                return Err(ErrorPayload::new(
                    ErrorCode::InvalidInput,
                    "消息正文超过单条消息大小上限",
                ));
            }
        }
        SessionOp::RespondApproval(aid, _, reason) => {
            *aid = validate_id(aid, "审批 ID")?.to_owned();
            if let Some(reason_text) = reason
                && reason_text.len() > MAX_MESSAGE_TEXT_BYTES
            {
                return Err(ErrorPayload::new(
                    ErrorCode::InvalidInput,
                    "拒绝理由超过单条消息大小上限",
                ));
            }
        }
        SessionOp::RespondQuestion(qid, answer) => {
            *qid = validate_id(qid, "提问 ID")?.to_owned();
            if answer
                .iter()
                .map(|a| {
                    a.item_id.len()
                        + a.text.len()
                        + a.option_ids.iter().map(String::len).sum::<usize>()
                })
                .sum::<usize>()
                > MAX_MESSAGE_TEXT_BYTES
            {
                return Err(ErrorPayload::new(
                    ErrorCode::InvalidInput,
                    "回答内容超过单条消息大小上限",
                ));
            }
        }
        SessionOp::Rename(title) => validate_session_title(title)?,
        _ => {}
    }
    if matches!(
        op,
        SessionOp::CancelQueue(_)
            | SessionOp::RespondApproval(_, _, _)
            | SessionOp::MarkRead(_)
            | SessionOp::Sleep
    ) {
        let _ = require_active_session(state, &session_id).await?;
    }
    let link_id = link_id.to_owned();
    run_detached(state, |s| async move {
        s.auth.link(&link_id).await?;
        let reply = match op {
            SessionOp::PromoteQueue(qid) => {
                let (queued, queue_id) =
                    s.sessions.promote_queued_message(&session_id, &qid).await?;
                Reply::MessageAccepted { queued, queue_id }
            }
            SessionOp::CancelQueue(qid) => {
                let msg = s.sessions.cancel_queued_message(&session_id, &qid).await?;
                Reply::QueuedMessage {
                    message: Box::new(msg),
                }
            }
            SessionOp::UpdateQueue(qid, text) => {
                // `sessions.update_queued_message` 在队列锁内原子校验 `MAX_QUEUE_TOTAL_BYTES`。
                s.sessions
                    .update_queued_message(&session_id, &qid, &text)
                    .await?;
                Reply::Ok
            }
            SessionOp::ResumeQueue => {
                s.sessions.resume_queue(&session_id).await?;
                Reply::Ok
            }
            SessionOp::Interrupt(false) => {
                s.sessions.interrupt_session(&session_id).await?;
                Reply::Ok
            }
            SessionOp::Interrupt(true) => {
                s.sessions.interrupt_session_all(&session_id).await?;
                Reply::Ok
            }
            SessionOp::RespondApproval(aid, decision, reason) => {
                s.sessions
                    .respond_approval(&session_id, &aid, decision, reason)
                    .await?;
                Reply::Ok
            }
            SessionOp::RespondQuestion(qid, answer) => {
                s.sessions
                    .respond_question_items(&session_id, &qid, &answer, None)
                    .await?;
                Reply::Ok
            }
            SessionOp::SetPermission(p) => {
                Reply::Session(Box::new(s.sessions.set_permission(&session_id, p).await?))
            }
            SessionOp::Rename(title) => Reply::Session(Box::new(
                s.sessions.rename_session(&session_id, &title).await?,
            )),
            SessionOp::Pin(pinned) => {
                Reply::Session(Box::new(s.sessions.pin_session(&session_id, pinned).await?))
            }
            SessionOp::MarkRead(updated_at) => Reply::Session(Box::new(
                s.sessions
                    .mark_session_read(&session_id, updated_at)
                    .await?,
            )),
            SessionOp::Compact => {
                s.sessions.compact_session(&session_id).await?;
                Reply::Ok
            }
            SessionOp::Wake => {
                Reply::Session(Box::new(s.sessions.wake_session(&session_id).await?))
            }
            SessionOp::Sleep => {
                Reply::Session(Box::new(s.sessions.sleep_session(&session_id).await?))
            }
        };
        Ok(reply)
    })
    .await
}

pub(super) async fn get_collab_turn_events(
    state: &AppState,
    parent_id: String,
    child_id: String,
    turn_id: String,
    after_seq: Option<u64>,
    limit: Option<u32>,
) -> Result<Reply, ErrorPayload> {
    let parent_id = validate_id(&parent_id, "父会话 ID")?;
    let child_id = validate_id(&child_id, "子会话 ID")?;
    let turn_id = validate_id(&turn_id, "轮次 ID")?;
    let page_limit = limit
        .unwrap_or(DEFAULT_COLLAB_TURN_EVENTS_LIMIT)
        .clamp(1, MAX_COLLAB_TURN_EVENTS_PAGE_LIMIT);
    let mut events = state
        .sessions
        .list_collab_turn_events(
            parent_id,
            child_id,
            turn_id,
            after_seq,
            page_limit.saturating_add(1),
        )
        .await?;
    let has_more = events.len() > page_limit as usize;
    if has_more {
        events.truncate(page_limit as usize);
    }
    Ok(Reply::CollabTurnEvents { events, has_more })
}

pub(super) async fn set_session_model(
    state: &Arc<AppState>,
    link_id: &str,
    session_id: String,
    model: String,
    opts: ModelOpts,
) -> Result<Reply, ErrorPayload> {
    let session_id = validate_id(&session_id, "会话 ID")?.to_owned();
    let existing = state.sessions.get_session(&session_id).await?;
    validate_child_delegated_model(state, &existing, existing.provider, Some(&model)).await?;
    let (effort, fast, thinking, context_tier) = opts;
    let link_id = link_id.to_owned();
    run_detached(state, |s| async move {
        s.auth.link(&link_id).await?;
        let session = s
            .sessions
            .set_model(&session_id, &model, effort, fast, thinking, context_tier)
            .await?;
        if session.parent_id.is_none() {
            remember_session_model(&s, &session).await;
        }
        Ok(Reply::Session(Box::new(session)))
    })
    .await
}

pub(super) async fn archive_session(
    state: &Arc<AppState>,
    link_id: &str,
    session_id: String,
    archived: bool,
) -> Result<Reply, ErrorPayload> {
    let session_id = validate_id(&session_id, "会话 ID")?.to_owned();
    join_detached(spawn_archive(
        Arc::clone(state),
        Some(link_id.to_owned()),
        session_id,
        archived,
    ))
    .await
}

pub(super) async fn reorder_pinned_sessions(
    state: &Arc<AppState>,
    link_id: &str,
    session_ids: Vec<String>,
) -> Result<Reply, ErrorPayload> {
    if session_ids.len() > MAX_REORDER_PINNED_SESSIONS {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            format!("置顶重排数量不能超过 {MAX_REORDER_PINNED_SESSIONS} 条"),
        ));
    }
    let mut seen_raw = std::collections::HashSet::with_capacity(session_ids.len());
    let mut seen_trimmed = std::collections::HashSet::with_capacity(session_ids.len());
    let mut validated = Vec::with_capacity(session_ids.len());
    for raw in &session_ids {
        // 先按原始串去重再校验，随后按规范化 ID 去重避免重复写入排序。
        if !seen_raw.insert(raw.as_str()) {
            continue;
        }
        let id = validate_id(raw, "会话 ID")?;
        if seen_trimmed.insert(id) {
            validated.push(id.to_owned());
        }
    }
    let link_id = link_id.to_owned();
    run_detached(state, |s| async move {
        s.auth.link(&link_id).await?;
        let sessions = s.sessions.reorder_pinned_sessions(&validated).await?;
        Ok(Reply::Sessions { sessions })
    })
    .await
}

pub(super) async fn list_processes(state: &AppState) -> Result<Reply, ErrorPayload> {
    Ok(Reply::Processes {
        processes: state.sessions.list_processes().await,
    })
}

/// 独立任务一经启动即负责提交和清理；按会话串行化归档提交与资源收尾/重开，防止并发交错。
pub(in crate::gateway) fn spawn_archive(
    state: Arc<AppState>,
    link_id: Option<String>,
    session_id: String,
    archived: bool,
) -> tokio::task::JoinHandle<Result<Reply, ErrorPayload>> {
    let permit = state.detached_tasks.track();
    tokio::spawn(async move {
        let _permit = permit;
        let lock = state.archive_locks.get_or_create(&session_id);
        let result = {
            let _guard = lock.lock().await;
            let auth_res = match link_id.as_deref() {
                Some(lid) => state.auth.link(lid).await.map(|_| ()),
                None => Ok(()),
            };
            match auth_res {
                Ok(()) => {
                    let res = state
                        .sessions
                        .archive_session(&session_id, archived)
                        .await
                        .map_err(ErrorPayload::from);
                    if archived {
                        workspace::cleanup_if_archived(&state, &session_id).await;
                    } else {
                        workspace::reopen_if_active(&state, &session_id).await;
                    }
                    res
                }
                Err(err) => Err(ErrorPayload::from(err)),
            }
        };
        drop(lock);
        state.archive_locks.prune(&session_id);
        Ok(Reply::Session(Box::new(result?)))
    })
}

/// 仅在用户显式操作成功后落盘规范化模型偏好并广播设置变更，写失败绝不影响主业务结果。
pub(in crate::gateway) async fn remember_session_model(state: &AppState, session: &Session) {
    let pref = ModelPref {
        model: session.model.clone(),
        effort: session.effort.clone(),
        fast: session.fast,
        thinking: session.thinking,
        context_tier: session.context_tier.clone(),
    };
    match state
        .settings
        .record_model_pref(session.provider, pref)
        .await
    {
        Ok(true) => notify_hub(state, HubScope::Settings).await,
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(
                provider = session.provider.as_str(),
                "保存模型偏好失败，已忽略以保持主业务结果: {err}"
            );
        }
    }
}
