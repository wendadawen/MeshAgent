//! 驱动审批与提问事件处理：统一处理内置总控免审、待决入队、人工等待计时与事件广播。

use std::collections::HashMap;

use mesh_protocol::{ApprovalRequest, Event, QuestionItem, QuestionRequest, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine::Engine;
use crate::sessions::live::{LiveSession, LiveState, provider_err};
use crate::util::now_ms;

/// 根据当前挂起审批/提问刷新会话的一句话待处理摘要（纯运行态，排除已在途/排队回答的异步提问）。
pub(in crate::sessions) fn sync_pending_summary(state: &mut LiveState) {
    state.session.pending_summary = compute_visible_pending_summary(
        &state.pending,
        &state.pending_questions,
        &state.in_flight_deferred_answers,
    );
}

pub(in crate::sessions) fn compute_pending_summary(
    pending: &[ApprovalRequest],
    questions: &[QuestionRequest],
) -> Option<String> {
    compute_visible_pending_summary(pending, questions, &HashMap::new())
}

pub(in crate::sessions) fn compute_visible_pending_summary(
    pending: &[ApprovalRequest],
    questions: &[QuestionRequest],
    in_flight_deferred: &HashMap<String, String>,
) -> Option<String> {
    if let Some(req) = pending.first() {
        let tool = req.tool_name.trim();
        let detail = compact_line(&req.summary, 64);
        let text = match (tool.is_empty(), detail.is_empty()) {
            (false, false) => format!("{tool} · {detail}"),
            (false, true) => tool.to_owned(),
            (true, false) => detail,
            (true, true) => "等待确认".to_owned(),
        };
        return Some(text);
    }
    let q = questions.iter().find(|item| {
        !item.awaiting_parent && !(item.deferred && in_flight_deferred.contains_key(&item.id))
    })?;
    let line = compact_line(&q.summary(), 72);
    Some(if line.is_empty() {
        "等待回答".to_owned()
    } else {
        line
    })
}

fn compact_line(raw: &str, max_chars: usize) -> String {
    let joined = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = joined.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// 判断底层驱动回报审批失败是否源于审批已失效/被取消（而非进程级致命故障）。
pub(in crate::sessions) fn is_stale_approval_error(msg: &str) -> bool {
    msg.contains("失效")
        || msg.contains("不存在")
        || msg.contains("未找到待处理")
        || msg.contains("已取消")
}

pub(super) async fn on_approval(
    engine: &Engine,
    live: &LiveSession,
    approval_id: String,
    tool_name: String,
    summary: String,
    detail: Option<String>,
) -> Result<(), SessionError> {
    // 无活跃回合时优先忽略孤立审批（包括免审工具），防止免审分支报错触发 abort_pump 误杀健康常驻驱动。
    if live.inner.lock().await.current_turn.is_none() {
        tracing::warn!(
            session_id = %live.id,
            approval_id,
            "无活跃回合时收到审批请求，已忽略以防会话卡死"
        );
        return Ok(());
    }
    // 仅由装配层注入的精确白名单校验器决定是否免审放行内置总控工具，禁止子串模糊匹配与跨层硬编码。
    let auto_allow = {
        let checker = engine.auto_approve_tool.read().await.clone();
        if let Some(check) = checker {
            let session = live.inner.lock().await.session.clone();
            check(&session, &tool_name)
        } else {
            false
        }
    };
    if auto_allow {
        let driver = {
            let state = live.inner.lock().await;
            if state.current_turn.is_none() || state.interrupting() {
                tracing::debug!(
                    session_id = %live.id,
                    approval_id,
                    "回合已结束或正在打断，跳过内置工具自动审批"
                );
                return Ok(());
            }
            state
                .driver
                .clone()
                .ok_or_else(|| SessionError::Provider("自动审批时驱动未就绪".into()))?
        };
        // 无法确定响应是否已被底层消费，不盲目重试或重复提交人工审批；
        // 打断/收尾期或审批已失效导致的回报失败不得触发 abort_pump 误杀健康驱动。
        if let Err(err) = driver
            .respond_approval(&approval_id, mesh_protocol::ApprovalDecision::Allow)
            .await
        {
            let msg = err.to_string();
            let graceful = {
                let state = live.inner.lock().await;
                state.current_turn.is_none() || state.interrupting()
            } || is_stale_approval_error(&msg);
            if graceful {
                tracing::warn!(
                    session_id = %live.id,
                    approval_id,
                    "内置工具自动审批回报失败（回合中断或请求已失效），保留健康驱动: {msg}"
                );
                return Ok(());
            }
            return Err(provider_err(err));
        }
        return Ok(());
    }
    let ((rev, session), request) = {
        let mut state = live.inner.lock().await;
        if state.current_turn.is_none() {
            tracing::warn!(
                session_id = %live.id,
                approval_id,
                "无活跃回合时收到审批请求，已忽略以防会话卡死"
            );
            return Ok(());
        }
        let mut request = ApprovalRequest {
            id: approval_id,
            session_id: state.session.id.clone(),
            tool_name,
            summary,
            detail,
            created_at: now_ms(),
        };
        if let Some(old) = state.pending.iter_mut().find(|old| old.id == request.id) {
            request.created_at = old.created_at;
            if *old == request {
                return Ok(());
            }
            old.clone_from(&request);
        } else {
            state.pending.push(request.clone());
        }
        state.mark_wait_start();
        state.session.status = SessionStatus::WaitingApproval;
        sync_pending_summary(&mut state);
        state.session.updated_at = now_ms();
        (state.snapshot(), request)
    };
    live.persist_snapshot(
        engine,
        rev,
        &session,
        Some(Event::ApprovalRequested { request }),
    )
    .await
}

pub(super) async fn on_question(
    engine: &Engine,
    live: &LiveSession,
    question_id: String,
    items: Vec<QuestionItem>,
    deferred: bool,
) -> Result<(), SessionError> {
    let has_team_router = engine.extra_mcps.read().await.is_some();
    live.commit_session_built_event(
        engine,
        |state| {
            let existing_idx = state
                .pending_questions
                .iter()
                .position(|old| old.id == question_id);
            let effective_deferred = existing_idx
                .map(|idx| state.pending_questions[idx].deferred)
                .unwrap_or(deferred);
            if !effective_deferred && state.current_turn.is_none() {
                tracing::warn!(
                    session_id = %live.id,
                    question_id,
                    "无活跃回合时收到阻塞提问，已忽略以防会话卡死"
                );
                return Ok(None);
            }
            let awaiting_parent =
                has_team_router && state.dispatched() && state.session.parent_id.is_some();
            let mut request = QuestionRequest {
                id: question_id,
                session_id: state.session.id.clone(),
                items,
                deferred,
                awaiting_parent,
                created_at: now_ms(),
            };
            let mut preview_questions = state.pending_questions.clone();
            if let Some(idx) = existing_idx {
                let old = &preview_questions[idx];
                // 同 ID 刷新仅更新问题内容，保留首次等待方式。
                request.created_at = old.created_at;
                request.awaiting_parent = old.awaiting_parent;
                request.deferred = old.deferred;
                if *old == request {
                    return Ok(None);
                }
                preview_questions[idx].clone_from(&request);
            } else {
                preview_questions.push(request.clone());
            }
            let mut candidate = state.session.clone();
            if !request.deferred {
                if !request.awaiting_parent {
                    candidate.status = SessionStatus::WaitingApproval;
                }
            } else if state.current_turn.is_none()
                && !state.session.archived
                && state.session.parent_id.is_none()
                && !request.awaiting_parent
            {
                // 空闲态收到异步提问保持 Idle 以避免阻断回复或切换，但置未读提醒用户。
                candidate.unread = true;
            }
            candidate.pending_summary = compute_visible_pending_summary(
                &state.pending,
                &preview_questions,
                &state.in_flight_deferred_answers,
            );
            candidate.updated_at = now_ms();
            Ok(Some((
                candidate,
                Some(Event::QuestionRequested {
                    request: request.clone(),
                }),
                request,
            )))
        },
        |state, candidate, request| {
            if let Some(old) = state
                .pending_questions
                .iter_mut()
                .find(|q| q.id == request.id)
            {
                *old = request.clone();
            } else {
                state.pending_questions.push(request.clone());
            }
            if !request.deferred {
                state.mark_wait_start();
                if !request.awaiting_parent {
                    state.session.status = SessionStatus::WaitingApproval;
                }
            } else if candidate.unread {
                state.session.unread = true;
                state.unread_at = candidate.updated_at;
            }
            sync_pending_summary(state);
            state.session.updated_at = candidate.updated_at;
        },
    )
    .await
    .map(|_| ())
}

#[cfg(test)]
#[path = "decisions_tests.rs"]
mod tests;
