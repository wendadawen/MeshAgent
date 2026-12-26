//! 用户排队、插话和终态续跑；所有出队操作均在调用方持有 action 锁时执行。

use std::sync::Arc;

use mesh_protocol::{
    DecisionActor, ErrorCode, ErrorPayload, Event, ImageAttachment, QueuedMessage, SessionStatus,
    TurnKind,
};
use mesh_providers::{ProviderError, TurnInput};
use uuid::Uuid;

use super::{LaunchError, TurnSpec, after_launch, launch_auto};
use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::{LiveSession, is_busy, provider_err};
use crate::sessions::queue_state::{Next, QueueGate};
use crate::util::now_ms;

/// 调用方持有本会话 action 锁，保证插话回执先于该轮结束事件落库。只在明确未投递时才排队。
pub(in crate::sessions) async fn try_steer(
    engine: &Engine,
    live: &LiveSession,
    text: &str,
    images: &[ImageAttachment],
) -> Result<bool, SessionError> {
    // 忙态斜杠命令（如 /compact、/clear 或自定义命令）绝不走轮内插话，一律排入等待队列。
    if text.trim_start().starts_with('/') {
        return Ok(false);
    }
    let (session_id, turn_id, driver) = {
        let state = live.inner.lock().await;
        if state.session.status != SessionStatus::Running
            || state.gate != QueueGate::Open
            || state.cold_launching()
            || state.interrupting()
            || !matches!(state.turn_kind(), Some(TurnKind::Chat | TurnKind::System))
        {
            return Ok(false);
        }
        let (Some(driver), Some(turn_id)) = (&state.driver, state.turn_id()) else {
            return Ok(false);
        };
        (
            state.session.id.clone(),
            turn_id.to_owned(),
            Arc::clone(driver),
        )
    };
    let input = TurnInput {
        text: text.to_owned(),
        images: images.to_vec(),
    };
    match driver.steer(&input).await {
        Ok(()) => {
            engine::publish(
                engine,
                Some(&session_id),
                Event::UserSteered {
                    turn_id,
                    text: input.text,
                    images: input.images,
                },
            )
            .await?;
            Ok(true)
        }
        Err(ProviderError::Unsupported(_)) => Ok(false),
        Err(err) => Err(provider_err(err)),
    }
}

/// 不支持原生插话时与显式排队使用相同的 FIFO 顺序。
pub(in crate::sessions) async fn enqueue(
    engine: &Engine,
    live: &LiveSession,
    text: String,
    images: Vec<ImageAttachment>,
) -> Result<String, SessionError> {
    enqueue_inner(engine, live, text, images, true).await
}

/// 审批拒绝理由回退排队：保留当前 `QueueGate`（不擅自释放打断搁置的旧排队消息）。
pub(in crate::sessions) async fn enqueue_preserving_gate(
    engine: &Engine,
    live: &LiveSession,
    text: String,
    images: Vec<ImageAttachment>,
) -> Result<String, SessionError> {
    enqueue_inner(engine, live, text, images, false).await
}

async fn enqueue_inner(
    engine: &Engine,
    live: &LiveSession,
    text: String,
    images: Vec<ImageAttachment>,
    resume_gate: bool,
) -> Result<String, SessionError> {
    let id = Uuid::new_v4().to_string();
    let message = QueuedMessage {
        id: id.clone(),
        text,
        images,
        queued_at: now_ms(),
    };
    live.edit_queue(engine, |state| {
        if resume_gate {
            state.open_gate_for_resume();
        }
        state.queue.push_back(message);
        Ok(())
    })
    .await?;
    Ok(id)
}

/// 空闲态提升：只有尚未提交的消息可以按原位置放回，严格保持 FIFO 顺序。
pub(in crate::sessions) async fn launch_promoted_message(
    engine: &Engine,
    live: &Arc<LiveSession>,
    msg: QueuedMessage,
    orig_pos: usize,
    resume: bool,
) -> Result<(), SessionError> {
    let msg_id = msg.id.clone();
    let answering_question_id = live
        .inner
        .lock()
        .await
        .in_flight_deferred_answers
        .iter()
        .find_map(|(qid, owner)| (owner == &msg_id).then(|| qid.clone()));
    let next = Next::User { msg, resume };
    let result = launch_next(engine, live, &next, answering_question_id.as_deref()).await;
    if matches!(result, Err(LaunchError::BeforeCommit(_))) {
        let restored = live
            .edit_queue(engine, |state| {
                match next {
                    Next::User { msg, .. } => {
                        let dest = orig_pos.min(state.queue.len());
                        state.queue.insert(dest, msg);
                    }
                    other => state.restore(other),
                }
                Ok(())
            })
            .await;
        if let Err(err) = restored {
            tracing::warn!("放回提升失败的排队消息时广播出错: {err}");
        }
    }
    after_launch(engine, live, result).await
}

/// 启动收尾后选出的下一项；用户消息出队后先广播最新队列。
async fn launch_next(
    engine: &Engine,
    live: &Arc<LiveSession>,
    next: &Next,
    answering_question_id: Option<&str>,
) -> Result<(), LaunchError> {
    let spec = match next {
        Next::User { msg, resume } => {
            live.edit_queue(engine, |_| Ok(())).await?;
            let mut spec = TurnSpec::chat(&msg.text, msg.images.clone(), *resume);
            if let Some(qid) = answering_question_id {
                spec = spec.with_answering_question(qid);
            }
            spec
        }
        Next::System(text) => TurnSpec::system(text),
        Next::Idle => return Ok(()),
    };
    launch_auto(engine, live, spec).await?;
    Ok(())
}

/// 续跑在入库前失败：放回队首、搁置用户队列（让驱动可回收）、置 `Error`+`unread` 并补发 `TurnFinished(ok=false)`。
async fn park_failed_launch(engine: &Engine, live: &LiveSession, next: Next, err: &SessionError) {
    let parked = live
        .edit_queue(engine, |state| {
            state.restore(next);
            if !state.queue.is_empty() || !state.system_queue.is_empty() {
                state.gate = QueueGate::Held;
            }
            Ok(())
        })
        .await;
    if let Err(err) = parked {
        tracing::warn!("广播续跑失败后的队列状态出错: {err}");
    }
    let (rev, session) = {
        let mut state = live.inner.lock().await;
        if state.session.archived || state.current_turn.is_some() || is_busy(state.session.status) {
            return;
        }
        state.session.status = SessionStatus::Error;
        state.session.unread = state.session.parent_id.is_none();
        state.session.updated_at = now_ms();
        state.snapshot()
    };
    let code = match err {
        SessionError::Provider(_) => ErrorCode::ProviderUnavailable,
        SessionError::Storage(_) => ErrorCode::Storage,
        SessionError::InvalidInput(_) => ErrorCode::InvalidInput,
        _ => ErrorCode::TurnFailed,
    };
    let finished_event = Event::TurnFinished {
        turn_id: Uuid::new_v4().to_string(),
        ok: false,
        interrupted: false,
        error: Some(ErrorPayload::new(code, err.to_string())),
        duration_ms: 0,
        wait_ms: 0,
        model: Some(engine::format_model_label(&session)),
        provider: Some(session.provider),
        usage: None,
        suppress_notify: false,
        git_base_sha: None,
        git_head_sha: None,
    };
    if let Err(err) = live
        .persist_snapshot(engine, rev, &session, Some(finished_event))
        .await
    {
        tracing::warn!("持久化续跑失败状态出错: {err}");
    }
}

/// 在对话轮次真正投递给驱动（或成功插话）后，统一清除匹配的异步提问并同步刷新摘要与广播 `QuestionResolved`。
/// 父会话代答时严禁越权清空已升级给人工的提问，指定 `target_question_id` 时仅闭合目标提问。
pub(super) async fn resolve_deferred_questions(
    engine: &Engine,
    live: &LiveSession,
    answer: &str,
    actor: DecisionActor,
    target_question_id: Option<&str>,
) {
    let is_parent = actor == DecisionActor::ParentSession;
    let (removed, snapshot) = {
        let mut state = live.inner.lock().await;
        let mut removed = Vec::new();
        let state_ref = &mut *state;
        let in_flight = &state_ref.in_flight_deferred_answers;
        state_ref.pending_questions.retain(|q| {
            let allowed_actor = !is_parent || q.awaiting_parent;
            let matched = match target_question_id {
                Some(tid) => q.id == tid,
                // 通用回复不误闭合已有在途/排队正式回答的异步提问。
                None => !in_flight.contains_key(&q.id),
            };
            if q.deferred && allowed_actor && matched {
                removed.push(q.id.clone());
                false
            } else {
                true
            }
        });
        if removed.is_empty() {
            return;
        }
        for qid in &removed {
            state.in_flight_deferred_answers.remove(qid);
        }
        crate::sessions::pump::sync_pending_summary(&mut state);
        state.session.updated_at = now_ms();
        (removed, state.snapshot())
    };
    let (rev, session) = snapshot;
    let mut iter = removed.into_iter();
    if let Some(first_id) = iter.next() {
        let event = Event::QuestionResolved {
            question_id: first_id.clone(),
            answer: answer.to_owned(),
            resolved_by: actor,
        };
        if let Err(err) = live
            .persist_snapshot(engine, rev, &session, Some(event))
            .await
        {
            tracing::warn!(
                session_id = %session.id,
                question_id = %first_id,
                "广播异步提问已解决事件失败: {err}"
            );
        }
    }
    for question_id in iter {
        let event = Event::QuestionResolved {
            question_id: question_id.clone(),
            answer: answer.to_owned(),
            resolved_by: actor,
        };
        if let Err(err) = engine::publish(engine, Some(&session.id), event).await {
            tracing::warn!(
                session_id = %session.id,
                question_id,
                "广播异步提问已解决事件失败: {err}"
            );
        }
    }
}

/// 所有终态走同一条续跑路径。连续投递失败时迭代消费已记账的轮次，避免递归和重复发送。
pub(in crate::sessions) async fn settle_after_turn(
    engine: &Engine,
    live: &Arc<LiveSession>,
) -> Result<(), SessionError> {
    loop {
        let (next, dirty) = {
            let mut state = live.inner.lock().await;
            if state.session.archived {
                drop(state);
                live.detach_if_idle_locked(engine, None).await;
                return Ok(());
            }
            (state.take_next(), state.mcp_dirty)
        };
        if matches!(next, Next::Idle) {
            if dirty {
                live.detach_if_idle_locked(engine, None).await;
            }
            return Ok(());
        }
        let answering_qid = match &next {
            Next::User { msg, .. } => live
                .inner
                .lock()
                .await
                .in_flight_deferred_answers
                .iter()
                .find_map(|(qid, owner)| (owner == &msg.id).then(|| qid.clone())),
            _ => None,
        };
        match launch_next(engine, live, &next, answering_qid.as_deref()).await {
            Ok(()) => return Ok(()),
            Err(LaunchError::BeforeCommit(err)) => {
                park_failed_launch(engine, live, next, &err).await;
                return Err(err);
            }
            Err(LaunchError::Committed {
                err,
                driver_unavailable: true,
            }) => {
                if let Next::User { msg, .. } = &next {
                    live.inner.lock().await.clear_deferred_answer_owner(&msg.id);
                }
                tracing::warn!("排队轮次因驱动不可用投递失败，暂停消费剩余队列：{err}");
                if live.inner.lock().await.mcp_dirty {
                    live.detach_if_idle_locked(engine, None).await;
                }
                return Err(err);
            }
            Err(LaunchError::Committed {
                err,
                driver_unavailable: false,
            }) => {
                if let Next::User { msg, .. } = &next {
                    live.inner.lock().await.clear_deferred_answer_owner(&msg.id);
                }
                tracing::warn!("排队轮次投递失败，继续处理下一项：{err}");
            }
        }
    }
}
