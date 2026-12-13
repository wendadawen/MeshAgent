//! 轮次与上下文压缩启动、启动失败回滚与排队插话管理。

use std::sync::Arc;
use std::time::Instant;

use mesh_protocol::{
    CollabTurn, CollabTurnStatus, ErrorCode, ErrorPayload, Event, ImageAttachment, QueuedMessage,
    Session, SessionStatus, TurnKind,
};
use mesh_providers::{DriverSession, ProviderError, TurnInput};
use uuid::Uuid;

use crate::sessions::SessionError;
use crate::sessions::collab::{
    CollabDispatch, CollabFinish, publish_collab_turn_locked, publish_turn_finished,
};
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::handoff::{build_handoff_context, wrap_with_handoff};
use crate::sessions::live::{LiveSession, is_busy, provider_err, queue_snapshot};

/// 未命名会话的标题为空（界面显示占位文字），首条消息发出时自动取消息开头。
const AUTO_TITLE_CHARS: usize = 18;

fn title_from_message(text: &str, images: &[ImageAttachment]) -> Option<String> {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let source = if collapsed.is_empty() {
        images.first().map(|img| img.name.trim().to_owned())?
    } else {
        collapsed
    };
    let title: String = source.chars().take(AUTO_TITLE_CHARS).collect();
    (!title.is_empty()).then_some(title)
}

/// 启动新一轮对话（支持文本 + 图片）；若底层驱动拉起失败则立即回滚状态为 `Error`。
pub(super) async fn begin_turn(
    engine: &Engine,
    live: &LiveSession,
    text: &str,
    images: Vec<ImageAttachment>,
) -> Result<(), SessionError> {
    begin_turn_with_kind(engine, live, TurnKind::Chat, text, images, None, true).await?;
    Ok(())
}

/// 启动一轮 Hub 系统唤醒回合（独立定时器/后台任务完工沿用原行为，不覆盖未命名会话标题）。
pub(super) async fn begin_system_turn(
    engine: &Engine,
    live: &LiveSession,
    text: &str,
) -> Result<(), SessionError> {
    begin_turn_with_kind(engine, live, TurnKind::System, text, Vec::new(), None, true).await?;
    Ok(())
}

/// 启动一轮协作自动继续回合：仅将有界内部提示送交驱动，绝不落盘或广播 `Event::UserMessage`，保留主 Agent 实际回复。
pub(super) async fn begin_collab_continue_turn(
    engine: &Engine,
    live: &LiveSession,
    text: &str,
) -> Result<(), SessionError> {
    begin_turn_with_kind(
        engine,
        live,
        TurnKind::System,
        text,
        Vec::new(),
        None,
        false,
    )
    .await?;
    Ok(())
}

/// 启动一轮父派工协作回合，并返回已落盘的 `CollabTurn`（启动失败时确保不遗留 `Running`）。
pub(super) async fn begin_collab_turn(
    engine: &Engine,
    live: &LiveSession,
    kind: TurnKind,
    text: &str,
    dispatch: CollabDispatch,
) -> Result<CollabTurn, SessionError> {
    begin_turn_with_kind(engine, live, kind, text, Vec::new(), Some(dispatch), true)
        .await?
        .ok_or_else(|| SessionError::Storage("协作轮次启动记录缺失".into()))
}

pub(super) async fn begin_turn_with_kind(
    engine: &Engine,
    live: &LiveSession,
    kind: TurnKind,
    text: &str,
    images: Vec<ImageAttachment>,
    collab: Option<CollabDispatch>,
    record_user_message: bool,
) -> Result<Option<CollabTurn>, SessionError> {
    let (pending, session) = {
        let mut state = live.inner.lock().await;
        (state.pending_handoff.take(), state.session.clone())
    };
    let handoff = match (pending, session.handoff_after_seq) {
        (None, Some(seq)) => build_handoff_context(engine, &session.id, seq).await?,
        (pending, _) => pending,
    };
    let driver_text = if let Some(ctx) = handoff.as_ref() {
        match wrap_with_handoff(engine, &session, ctx, text).await {
            Ok(payload) => payload,
            Err(err) => {
                live.inner.lock().await.pending_handoff = handoff;
                return Err(err);
            }
        }
    } else {
        if session.handoff_after_seq.is_some() {
            live.inner.lock().await.session.handoff_after_seq = None;
        }
        text.to_owned()
    };
    let input = TurnInput {
        text: driver_text,
        images: images.clone(),
    };
    let user_payload = record_user_message.then_some((text, images));
    let (driver, saved_collab) = match reserve_turn(engine, live, kind, user_payload, collab).await
    {
        Ok(reserved) => reserved,
        Err(err) => {
            if let Some(ctx) = handoff {
                live.inner.lock().await.pending_handoff = Some(ctx);
            }
            return Err(err);
        }
    };
    // 交接文本挂入 in_flight_handoff，仅在本轮 TurnFinished(ok=true) 时结清；失败或打断时自动回滚。
    if let Some(ctx) = handoff {
        live.inner.lock().await.in_flight_handoff = Some(ctx);
    }
    let outcome = driver.send_turn(input).await;
    finish_launch(engine, live, saved_collab.as_ref(), outcome).await?;
    Ok(saved_collab)
}

/// 启动一轮上下文压缩，与普通轮次共享状态流转和失败回滚机制。
pub(super) async fn begin_compact(engine: &Engine, live: &LiveSession) -> Result<(), SessionError> {
    let (driver, _) = reserve_turn(engine, live, TurnKind::Compact, None, None).await?;
    let outcome = driver.compact().await;
    finish_launch(engine, live, None, outcome).await
}

async fn rollback_reserved_turn(
    engine: &Engine,
    live: &LiveSession,
    prev_session: &Session,
    prev_hold_queue: bool,
    persisted_running: bool,
) {
    {
        let mut state = live.inner.lock().await;
        state.session = prev_session.clone();
        state.dispatched = false;
        state.turn_id = None;
        state.turn_input_seq = None;
        state.turn_model_label = None;
        state.turn_provider = None;
        state.turn_started_at = None;
        state.wait_started_at = None;
        state.wait_accumulated_ms = 0;
        state.hold_queue = prev_hold_queue;
    }
    if persisted_running {
        let _ = engine::persist(engine, prev_session).await;
        let _ = engine::publish_session(engine, prev_session).await;
    }
}

async fn reserve_turn(
    engine: &Engine,
    live: &LiveSession,
    kind: TurnKind,
    user_payload: Option<(&str, Vec<ImageAttachment>)>,
    collab: Option<CollabDispatch>,
) -> Result<(Arc<dyn DriverSession>, Option<CollabTurn>), SessionError> {
    let (driver, turn_id, session, prev_session, prev_hold_queue) = {
        let mut state = live.inner.lock().await;
        if state.session.archived {
            return Err(SessionError::Archived);
        }
        if is_busy(state.session.status) {
            return Err(SessionError::Busy);
        }
        let driver = state
            .driver
            .clone()
            .ok_or_else(|| SessionError::Provider("会话驱动未就绪".into()))?;
        let prev_session = state.session.clone();
        let prev_hold_queue = state.hold_queue;
        if kind == TurnKind::Chat
            && let Some((text, images)) = &user_payload
            && state.session.title.is_empty()
            && let Some(title) = title_from_message(text, images)
        {
            state.session.title = title;
        }
        let turn_id = collab
            .as_ref()
            .map(|c| c.turn_id)
            .unwrap_or_else(Uuid::new_v4)
            .to_string();
        state.dispatched = collab.is_some();
        state.turn_id = Some(turn_id.clone());
        state.turn_model_label = Some(format_model_label(&state.session));
        state.turn_provider = Some(state.session.provider);
        state.turn_started_at = Some(Instant::now());
        state.wait_started_at = None;
        state.wait_accumulated_ms = 0;
        if kind == TurnKind::System && !state.queue.is_empty() {
            // 仅在已有被搁置的用户排队时保持搁置态，避免独立系统提醒结束后顺带自动拉起用户排队。
            state.hold_queue = true;
        }
        state.session.status = SessionStatus::Running;
        state.session.unread = false;
        state.session.updated_at = now_ms();
        (
            driver,
            turn_id,
            state.session.clone(),
            prev_session,
            prev_hold_queue,
        )
    };

    let session_id = session.id.clone();
    if let Err(err) = engine::persist(engine, &session).await {
        rollback_reserved_turn(engine, live, &prev_session, prev_hold_queue, false).await;
        return Err(err);
    }
    if let Err(err) = engine::publish_session(engine, &session).await {
        rollback_reserved_turn(engine, live, &prev_session, prev_hold_queue, true).await;
        return Err(err);
    }
    if let Some((text, images)) = user_payload {
        match engine::publish(
            engine,
            Some(&session_id),
            Event::UserMessage {
                text: text.to_owned(),
                images,
            },
        )
        .await
        {
            Ok(input) => {
                if kind == TurnKind::Chat {
                    live.inner.lock().await.turn_input_seq = Some(input.seq);
                }
            }
            Err(err) => {
                rollback_reserved_turn(engine, live, &prev_session, prev_hold_queue, true).await;
                return Err(err);
            }
        }
    }
    // 串行落盘 TurnStarted 与 Running 协作轮次后再广播，确保订阅方看到 TurnStarted 时库内记录已就绪且启动失败不留 Running。
    let saved_collab = {
        let guard = engine.publish_lock.lock().await;
        let started_env = match engine
            .store
            .append_event(
                Some(&session_id),
                Event::TurnStarted {
                    turn_id: turn_id.clone(),
                    kind,
                },
            )
            .await
            .map_err(engine::map_store)
        {
            Ok(env) => env,
            Err(err) => {
                drop(guard);
                rollback_reserved_turn(engine, live, &prev_session, prev_hold_queue, true).await;
                return Err(err);
            }
        };
        if let Some(dispatch) = collab {
            let running = CollabTurn {
                turn_id: turn_id.clone(),
                parent_id: dispatch.parent_id,
                child_id: session_id.clone(),
                round: dispatch.round,
                status: CollabTurnStatus::Running,
                start_seq: Some(started_env.seq),
                end_seq: None,
                summary: None,
                error: None,
                handled_at: None,
                created_at: now_ms(),
                finished_at: None,
            };
            match engine
                .store
                .upsert_collab_turn(&running)
                .await
                .map_err(engine::map_store)
            {
                Ok(saved) => {
                    let _ = engine.events.send(started_env);
                    if let Err(err) =
                        publish_collab_turn_locked(engine, &guard, saved.clone()).await
                    {
                        tracing::warn!(
                            parent_id = %saved.parent_id,
                            child_id = %saved.child_id,
                            turn_id = %saved.turn_id,
                            "广播协作开始事件失败: {err}"
                        );
                    }
                    Some(saved)
                }
                Err(err) => {
                    let _ = engine.events.send(started_env);
                    drop(guard);
                    let Some(finished) = live.inner.lock().await.finish_turn_state(false, false)
                    else {
                        return Err(err);
                    };
                    let _ = engine::persist(engine, &finished.session).await;
                    let _ = engine::publish_session(engine, &finished.session).await;
                    let _ = publish_turn_finished(
                        engine,
                        &finished,
                        false,
                        false,
                        Some(ErrorPayload::new(ErrorCode::TurnFailed, err.to_string())),
                        None,
                        None,
                        None,
                    )
                    .await;
                    return Err(err);
                }
            }
        } else {
            let _ = engine.events.send(started_env);
            None
        }
    };
    Ok((driver, saved_collab))
}

async fn finish_launch(
    engine: &Engine,
    live: &LiveSession,
    collab: Option<&CollabTurn>,
    outcome: Result<(), ProviderError>,
) -> Result<(), SessionError> {
    let Err(err) = outcome else {
        return Ok(());
    };
    let error = ErrorPayload::new(ErrorCode::ProviderUnavailable, err.to_string());
    let Some(finished) = live.inner.lock().await.finish_turn_state(false, false) else {
        return Err(provider_err(err));
    };
    let _ = engine::persist(engine, &finished.session).await;
    let _ = engine::publish_session(engine, &finished.session).await;
    let collab_meta = collab.map(|c| CollabFinish {
        parent_id: c.parent_id.as_str(),
        force_handled: true,
        fallback_end_seq: c.start_seq,
    });
    let _ = publish_turn_finished(
        engine,
        &finished,
        false,
        false,
        Some(error),
        None,
        None,
        collab_meta,
    )
    .await;
    if finished.reset_failed_handoff_driver {
        live.force_stop_and_emit(engine).await;
    }
    Err(provider_err(err))
}

/// 调用方持有本会话 action 锁，保证插话回执先于该轮结束事件落库。只在明确未投递时才排队。
pub(super) async fn try_steer(
    engine: &Engine,
    live: &LiveSession,
    text: &str,
    images: &[ImageAttachment],
) -> Result<bool, SessionError> {
    let (session_id, turn_id, driver) = {
        let state = live.inner.lock().await;
        if state.session.status != SessionStatus::Running
            || state.hold_queue
            || state.turn_input_seq.is_none()
        {
            return Ok(false);
        }
        let (Some(driver), Some(turn_id)) = (&state.driver, &state.turn_id) else {
            return Ok(false);
        };
        (
            state.session.id.clone(),
            turn_id.clone(),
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
pub(super) async fn enqueue(
    engine: &Engine,
    live: &LiveSession,
    text: String,
    images: Vec<ImageAttachment>,
) -> Result<String, SessionError> {
    let id = Uuid::new_v4().to_string();
    let (session_id, queue) = {
        let mut state = live.inner.lock().await;
        let message = QueuedMessage {
            id: id.clone(),
            text,
            images,
            queued_at: now_ms(),
        };
        state.queue.push_back(message);
        (state.session.id.clone(), queue_snapshot(&state.queue))
    };
    engine::publish(engine, Some(&session_id), Event::QueueUpdated { queue }).await?;
    Ok(id)
}

/// 拼装可读的模型参数标签（如 `grok-4.7 · 256k · medium · fast`），记录于回合页脚。
pub(super) fn format_model_label(session: &Session) -> String {
    let mut label = session.model.clone();
    if let Some(tier) = session.context_tier.as_deref().filter(|s| !s.is_empty()) {
        label.push_str(" · ");
        label.push_str(tier);
    }
    if let Some(eff) = session.effort.as_deref().filter(|s| !s.is_empty()) {
        label.push_str(" · ");
        label.push_str(eff);
    }
    if session.thinking {
        label.push_str(" · thinking");
    }
    if session.fast {
        label.push_str(" · fast");
    }
    label
}
