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
use crate::sessions::queue_state::{
    QueueGate, check_agy_deferred_images, check_queue_enqueue_budget, queue_snapshot, queued_meta,
};
use crate::util::now_ms;

/// 轮内插话投递结果：显式区分「已投递但落库广播失败」与「确定未投递」，严禁二次入队双投递。
pub(in crate::sessions) enum SteerOutcome {
    Steered,
    NotSteered,
    SteeredPersistFailed(SessionError),
}

/// 轮内插话对异步提问的闭合策略。
pub(in crate::sessions) enum DeferredSteer<'a> {
    /// 审批拒绝附言：不闭合任何异步提问。
    Ignore,
    /// Hub 的系统提示：只送给驱动，时间线不记用户消息。
    System,
    /// 显式回答某条异步提问：精准闭合目标提问，且不因文本以 `/` 开头而被误判为斜杠命令。
    AnswerQuestion(&'a str),
}

/// 调用方持有本会话 action 锁，保证插话回执先于该轮结束事件落库。只在明确未投递时才排队。
pub(in crate::sessions) async fn try_steer(
    engine: &Engine,
    live: &LiveSession,
    text: &str,
    images: &[ImageAttachment],
    send_key: Option<&str>,
    deferred: DeferredSteer<'_>,
) -> Result<SteerOutcome, SessionError> {
    // 忙态斜杠命令（如 /compact、/clear 或自定义命令）绝不走轮内插话，一律排入等待队列；显式回答提问除外。
    if !matches!(deferred, DeferredSteer::AnswerQuestion(_)) && text.trim_start().starts_with('/') {
        return Ok(SteerOutcome::NotSteered);
    }
    let (session_id, turn_id, driver, context) = {
        let state = live.inner.lock().await;
        // 直聊中的派工答复另起一轮，避免答案和结论混入无关对话。
        if matches!(deferred, DeferredSteer::AnswerQuestion(_))
            && state.session.parent_id.is_some()
            && !state.dispatched()
        {
            return Ok(SteerOutcome::NotSteered);
        }
        if state.session.status != SessionStatus::Running
            || state.gate != QueueGate::Open
            || state.cold_launching()
            || state.waiting_resume()
            || state.interrupting()
            || !matches!(state.turn_kind(), Some(TurnKind::Chat | TurnKind::System))
        {
            return Ok(SteerOutcome::NotSteered);
        }
        let (Some(driver), Some(turn_id)) = (&state.driver, state.turn_id()) else {
            return Ok(SteerOutcome::NotSteered);
        };
        (
            state.session.id.clone(),
            turn_id.to_owned(),
            Arc::clone(driver),
            match deferred {
                DeferredSteer::AnswerQuestion(id) => {
                    super::delivery::question_context(&state, id, false)
                }
                DeferredSteer::Ignore | DeferredSteer::System => None,
            },
        )
    };
    let input = TurnInput {
        delivery_id: send_key.map(str::to_owned),
        text: context.map_or_else(
            || text.to_owned(),
            |q| format!("{q}\n\n[用户最新消息]\n{text}"),
        ),
        images: images.to_vec(),
    };
    match driver.steer(&input).await {
        Ok(()) => {
            let system = matches!(deferred, DeferredSteer::System);
            if let Some(turn) = live.inner.lock().await.current_turn.as_mut() {
                // 插过话后自动继续只发续跑提示，不重投原消息。
                turn.produced = true;
                turn.input = None;
                turn.quiet &= system;
            }
            if system {
                return Ok(SteerOutcome::Steered);
            }
            if let Err(err) = engine::publish(
                engine,
                Some(&session_id),
                Event::UserSteered {
                    turn_id,
                    text: text.to_owned(),
                    images: input.images,
                    send_key: send_key.map(str::to_owned),
                },
            )
            .await
            {
                return Ok(SteerOutcome::SteeredPersistFailed(err));
            }
            if let DeferredSteer::AnswerQuestion(qid) = deferred
                && let Err(err) =
                    resolve_deferred_question(engine, live, text, DecisionActor::Human, qid).await
            {
                return Ok(SteerOutcome::SteeredPersistFailed(err));
            }
            Ok(SteerOutcome::Steered)
        }
        Err(ProviderError::Unsupported(_)) => Ok(SteerOutcome::NotSteered),
        Err(err) => Err(provider_err(err)),
    }
}

/// 不支持原生插话时与显式排队使用相同的 FIFO 顺序。
pub(in crate::sessions) async fn enqueue(
    engine: &Engine,
    live: &LiveSession,
    text: String,
    images: Vec<ImageAttachment>,
    send_key: Option<String>,
) -> Result<String, SessionError> {
    enqueue_inner(engine, live, (text, images, send_key), true, false, None).await
}

/// 忙态人工回答 `deferred` 提问并原子解除协作自动继续暂停标记（入队失败绝不误解除暂停）。
pub(in crate::sessions) async fn enqueue_with_resume(
    engine: &Engine,
    live: &LiveSession,
    text: String,
    images: Vec<ImageAttachment>,
    clear_auto_continue_paused: bool,
    question_id: Option<&str>,
) -> Result<String, SessionError> {
    enqueue_inner(
        engine,
        live,
        (text, images, None),
        true,
        clear_auto_continue_paused,
        question_id,
    )
    .await
}

/// 审批拒绝理由回退排队：保留当前 `QueueGate`（不擅自释放打断搁置的旧排队消息）。
pub(in crate::sessions) async fn enqueue_preserving_gate(
    engine: &Engine,
    live: &LiveSession,
    text: String,
    images: Vec<ImageAttachment>,
) -> Result<String, SessionError> {
    enqueue_inner(engine, live, (text, images, None), false, false, None).await
}

async fn enqueue_inner(
    engine: &Engine,
    live: &LiveSession,
    (text, images, send_key): (String, Vec<ImageAttachment>, Option<String>),
    resume_gate: bool,
    clear_auto_continue_paused: bool,
    question_id: Option<&str>,
) -> Result<String, SessionError> {
    let id = Uuid::new_v4().to_string();
    let image_bytes: usize = images.iter().map(|img| img.data_base64.len()).sum();
    let message = QueuedMessage {
        id: id.clone(),
        text,
        images,
        send_key,
    };
    let preview = queued_meta(&message);
    live.commit_queue_edit_with_resume(
        engine,
        clear_auto_continue_paused,
        Some((&message, question_id)),
        |state| {
            check_queue_enqueue_budget(&state.queue, preview.text.len(), image_bytes)?;
            let mut queue = queue_snapshot(&state.queue);
            queue.push(preview);
            let next_gate = if resume_gate && state.gate == QueueGate::Held {
                QueueGate::Open
            } else {
                state.gate
            };
            Ok((queue, next_gate == QueueGate::Held, ()))
        },
        |state, ()| {
            if resume_gate {
                state.open_gate_for_resume();
            }
            state.queue.push_back(message.clone());
            if let Some(qid) = question_id {
                state
                    .in_flight_deferred_answers
                    .insert(qid.to_owned(), id.clone());
            }
        },
    )
    .await?;
    Ok(id)
}

/// 空闲态提升：提交成功后再移除原位置的消息。
pub(in crate::sessions) async fn launch_promoted_message(
    engine: &Engine,
    live: &Arc<LiveSession>,
    msg: QueuedMessage,
    resume: bool,
) -> Result<(), SessionError> {
    let result = launch_next(engine, live, msg, resume).await;
    after_launch(engine, live, result).await
}

async fn launch_next(
    engine: &Engine,
    live: &Arc<LiveSession>,
    msg: QueuedMessage,
    resume: bool,
) -> Result<(), LaunchError> {
    let qid = {
        let state = live.inner.lock().await;
        check_agy_deferred_images(&state, &msg.images)?;
        state
            .in_flight_deferred_answers
            .iter()
            .find_map(|(qid, owner)| (owner == &msg.id).then(|| qid.clone()))
    };
    let mut spec = TurnSpec::chat(&msg.text, msg.images, resume);
    spec.queued_id = Some(msg.id);
    spec.send_key = msg.send_key;
    if let Some(id) = qid {
        spec = spec.with_answering_question(&id);
    }
    launch_auto(engine, live, spec).await?;
    Ok(())
}

/// 续跑在入库前失败：保留原队首并搁置，
/// 再广播 `QueueUpdated`、置 `Error`+`unread` 并补发 `TurnFinished(ok=false)`。
async fn park_failed_launch(engine: &Engine, live: &LiveSession, err: &SessionError) {
    let (session_id, queue, held) = {
        let mut state = live.inner.lock().await;
        if !state.queue.is_empty() {
            state.gate = QueueGate::Held;
        }
        (
            state.session.id.clone(),
            queue_snapshot(&state.queue),
            state.is_queue_held(),
        )
    };
    if let Err(pub_err) = engine::publish(
        engine,
        Some(&session_id),
        Event::QueueUpdated { queue, held },
    )
    .await
    {
        tracing::warn!("广播续跑失败后的队列状态出错: {pub_err}");
    }
    let (rev, session) = {
        let mut state = live.inner.lock().await;
        if state.session.archived || state.current_turn.is_some() || is_busy(state.session.status) {
            return;
        }
        state.session.status = SessionStatus::Error;
        state.session.unread = state.session.parent_id.is_none();
        state.session.updated_at = now_ms().max(state.session.updated_at.saturating_add(1));
        state.unread_at = state.session.updated_at;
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
        unseen_steers: Vec::new(),
    };
    if let Err(err) = live
        .persist_snapshot(engine, rev, &session, Some(finished_event))
        .await
    {
        tracing::warn!("持久化续跑失败状态出错: {err}");
    }
}

/// 只结清本次投递绑定的题目，父会话只能代答归它回答的问题。
pub(super) async fn resolve_deferred_question(
    engine: &Engine,
    live: &LiveSession,
    answer: &str,
    actor: DecisionActor,
    qid: &str,
) -> Result<(), SessionError> {
    if answer.trim().is_empty() {
        return Ok(());
    }
    live.commit_session_built_event(
        engine,
        |state| {
            if !state.pending_questions.iter().any(|q| {
                q.id == qid
                    && q.deferred
                    && (actor != DecisionActor::ParentSession || q.awaiting_parent)
            }) {
                return Ok(None);
            }
            let mut next = state.session.clone();
            let mut questions = state.pending_questions.clone();
            questions.retain(|q| q.id != qid);
            next.pending_summary = crate::sessions::pump::compute_visible_pending_summary(
                &state.pending,
                &questions,
                &state.in_flight_deferred_answers,
            );
            next.updated_at = now_ms();
            Ok(Some((
                next,
                Some(Event::QuestionResolved {
                    question_id: qid.to_owned(),
                    answer: answer.to_owned(),
                    resolved_by: actor,
                }),
                questions,
            )))
        },
        |state, next, questions| {
            state.pending_questions = questions;
            state.in_flight_deferred_answers.remove(qid);
            state.session.pending_summary = next.pending_summary.clone();
            state.session.updated_at = next.updated_at;
        },
    )
    .await?;
    Ok(())
}

/// 所有终态走同一条续跑路径。连续投递失败时迭代消费已记账的轮次，避免递归和重复发送。
pub(in crate::sessions) async fn settle_after_turn(
    engine: &Engine,
    live: &Arc<LiveSession>,
) -> Result<(), SessionError> {
    loop {
        let (next, dirty) = {
            let mut state = live.inner.lock().await;
            if *live.draining.borrow() {
                state.hold_if_nonempty();
                return Ok(());
            }
            if state.session.archived {
                drop(state);
                live.detach_if_idle_locked(engine, None).await;
                return Ok(());
            }
            (state.next_queued(), state.mcp_dirty)
        };
        let Some((msg, resume)) = next else {
            if dirty {
                live.detach_if_idle_locked(engine, None).await;
            }
            return Ok(());
        };
        match launch_next(engine, live, msg, resume).await {
            Ok(()) => return Ok(()),
            Err(LaunchError::BeforeCommit(err)) => {
                park_failed_launch(engine, live, &err).await;
                return Err(err);
            }
            Err(LaunchError::Committed(err)) => {
                if live.inner.lock().await.is_queue_held() {
                    return Err(err);
                }
                tracing::warn!("排队轮次投递失败，继续处理下一项：{err}");
            }
        }
    }
}

#[cfg(test)]
#[path = "queue_tests.rs"]
mod tests;
