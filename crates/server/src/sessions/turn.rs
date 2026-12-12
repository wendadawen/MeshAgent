//! 轮次与上下文压缩启动、启动失败回滚与排队插话管理。

use std::sync::Arc;
use std::time::Instant;

use mesh_protocol::{
    ErrorCode, ErrorPayload, Event, ImageAttachment, QueuedMessage, Session, SessionStatus,
    TurnKind,
};
use mesh_providers::{DriverSession, ProviderError, TurnInput};
use uuid::Uuid;

use crate::sessions::SessionError;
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
    begin_turn_with_kind(engine, live, TurnKind::Chat, text, images).await
}

/// 启动一轮 Hub 系统唤醒回合（不覆盖未命名会话标题）。
pub(super) async fn begin_system_turn(
    engine: &Engine,
    live: &LiveSession,
    text: &str,
) -> Result<(), SessionError> {
    begin_turn_with_kind(engine, live, TurnKind::System, text, Vec::new()).await
}

async fn begin_turn_with_kind(
    engine: &Engine,
    live: &LiveSession,
    kind: TurnKind,
    text: &str,
    images: Vec<ImageAttachment>,
) -> Result<(), SessionError> {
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
    let (driver, session_id) = match reserve_turn(engine, live, kind, Some((text, images))).await {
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
    finish_launch(engine, live, &session_id, outcome).await
}

/// 启动一轮上下文压缩，与普通轮次共享状态流转和失败回滚机制。
pub(super) async fn begin_compact(engine: &Engine, live: &LiveSession) -> Result<(), SessionError> {
    let (driver, session_id) = reserve_turn(engine, live, TurnKind::Compact, None).await?;
    let outcome = driver.compact().await;
    finish_launch(engine, live, &session_id, outcome).await
}

/// 清空会话上下文：停止旧热进程并清空 `external_id` 与上下文用量，历史事件仍在 SQLite 保留。
pub(super) async fn reset_context(
    engine: &Engine,
    live: &LiveSession,
) -> Result<Session, SessionError> {
    {
        let state = live.inner.lock().await;
        if state.session.archived {
            return Err(SessionError::Archived);
        }
        if is_busy(state.session.status) {
            return Err(SessionError::Busy);
        }
    }
    let _ = live.force_stop().await;
    let (mut session, had_queue) = {
        let state = live.inner.lock().await;
        (state.session.clone(), !state.queue.is_empty())
    };
    session.external_id = None;
    session.handoff_after_seq = None;
    if let Some(profiles) = session.agent_profiles.as_mut() {
        for profile in profiles {
            profile.external_id = None;
            profile.through_seq = 0;
        }
    }
    session.context_used = Some(0);
    session.status = SessionStatus::Idle;
    session.updated_at = now_ms();

    let mut events = vec![Event::SessionUpdated {
        session: Box::new(session.clone()),
    }];
    if had_queue {
        events.push(Event::QueueUpdated { queue: Vec::new() });
    }
    events.push(Event::SessionCleared);
    let _publish = engine.publish_lock.lock().await;
    let envelopes = engine
        .store
        .save_session_events(&session, events)
        .await
        .map_err(engine::map_store)?;
    {
        let mut state = live.inner.lock().await;
        state.queue.clear();
        state.system_queue.clear();
        state.pending_questions.clear();
        state.hold_queue = false;
        state.pending_handoff = None;
        state.in_flight_handoff = None;
        state.session = session.clone();
    }
    for envelope in envelopes {
        let _ = engine.events.send(envelope);
    }
    Ok(session)
}

async fn reserve_turn(
    engine: &Engine,
    live: &LiveSession,
    kind: TurnKind,
    user_payload: Option<(&str, Vec<ImageAttachment>)>,
) -> Result<(Arc<dyn DriverSession>, String), SessionError> {
    let (driver, turn_id, session) = {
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
        if kind == TurnKind::Chat
            && let Some((text, images)) = &user_payload
            && state.session.title.is_empty()
            && let Some(title) = title_from_message(text, images)
        {
            state.session.title = title;
        }
        let turn_id = Uuid::new_v4().to_string();
        state.turn_id = Some(turn_id.clone());
        state.turn_model_label = Some(format_model_label(&state.session));
        state.turn_provider = Some(state.session.provider);
        state.turn_started_at = Some(Instant::now());
        state.wait_started_at = None;
        state.wait_accumulated_ms = 0;
        state.session.status = SessionStatus::Running;
        state.session.unread = false;
        state.session.updated_at = now_ms();
        (driver, turn_id, state.session.clone())
    };

    let session_id = session.id.clone();
    engine::persist(engine, &session).await?;
    engine::publish_session(engine, &session).await?;
    if let Some((text, images)) = user_payload {
        let input = engine::publish(
            engine,
            Some(&session_id),
            Event::UserMessage {
                text: text.to_owned(),
                images,
            },
        )
        .await?;
        if kind == TurnKind::Chat {
            live.inner.lock().await.turn_input_seq = Some(input.seq);
        }
    }
    engine::publish(
        engine,
        Some(&session_id),
        Event::TurnStarted { turn_id, kind },
    )
    .await?;
    Ok((driver, session_id))
}

async fn finish_launch(
    engine: &Engine,
    live: &LiveSession,
    session_id: &str,
    outcome: Result<(), ProviderError>,
) -> Result<(), SessionError> {
    let Err(err) = outcome else {
        return Ok(());
    };
    let error = ErrorPayload::new(ErrorCode::ProviderUnavailable, err.to_string());
    let finished = live.inner.lock().await.finish_turn_state(false, false);
    let _ = engine::persist(engine, &finished.session).await;
    let _ = engine::publish_session(engine, &finished.session).await;
    let _ = engine::publish(
        engine,
        Some(session_id),
        Event::TurnFinished {
            turn_id: finished.turn_id,
            ok: false,
            interrupted: false,
            error: Some(error),
            duration_ms: finished.duration_ms,
            wait_ms: finished.wait_ms,
            model: Some(finished.model_label),
            provider: Some(finished.provider),
            external_id: None,
            usage: None,
        },
    )
    .await;
    if finished.reset_failed_handoff_driver {
        live.force_stop_and_emit(engine).await;
    }
    Err(provider_err(err))
}

/// 将忙时消息加入队列（`front = true` 用于中途插话，插到队首并清除暂停标记）。
pub(super) async fn enqueue(
    engine: &Engine,
    live: &LiveSession,
    text: String,
    images: Vec<ImageAttachment>,
    front: bool,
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
        if front {
            state.hold_queue = false;
            state.queue.push_front(message);
        } else {
            state.queue.push_back(message);
        }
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
