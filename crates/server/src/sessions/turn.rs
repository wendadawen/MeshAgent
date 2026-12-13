//! 轮次与上下文压缩启动、异步冷启动预热、启动失败回滚与排队插话管理。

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
use crate::sessions::continuity;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{LiveSession, is_busy, provider_err, queue_snapshot};
use crate::sessions::records::title_from_message;

/// 单轮启动各阶段耗时（毫秒），供 `send_message` 与回合启动诊断日志汇总。
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct TurnLaunchTiming {
    pub db_ms: u64,
    pub send_turn_ms: u64,
}

/// 启动新一轮对话（支持文本 + 图片）；若底层驱动拉起失败则立即回滚状态为 `Error`。
pub(super) async fn begin_turn(
    engine: &Engine,
    live: &LiveSession,
    text: &str,
    images: Vec<ImageAttachment>,
) -> Result<(), SessionError> {
    begin_chat_turn(engine, live, text, images, false).await?;
    Ok(())
}

/// 启动用户触发的新一轮对话，并在同一事务内按需解除顶层会话的协作自动继续暂停标记。
pub(super) async fn begin_chat_turn(
    engine: &Engine,
    live: &LiveSession,
    text: &str,
    images: Vec<ImageAttachment>,
    clear_auto_continue_paused: bool,
) -> Result<TurnLaunchTiming, SessionError> {
    let (_, timing) = begin_turn_with_kind(
        engine,
        live,
        TurnKind::Chat,
        text,
        images,
        None,
        true,
        clear_auto_continue_paused,
    )
    .await?;
    Ok(timing)
}

/// 启动一轮 Hub 系统唤醒回合（独立定时器/后台任务完工沿用原行为，不覆盖未命名会话标题）。
pub(super) async fn begin_system_turn(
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
        true,
        false,
    )
    .await?;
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
    let (saved, _) = begin_turn_with_kind(
        engine,
        live,
        kind,
        text,
        Vec::new(),
        Some(dispatch),
        true,
        false,
    )
    .await?;
    saved.ok_or_else(|| SessionError::Storage("协作轮次启动记录缺失".into()))
}

/// 冷启动异步发消息：先原子落盘并广播 `Running` + `UserMessage` + `TurnStarted`，再转后台预热并投递驱动。
pub(super) async fn spawn_cold_chat_turn(
    engine: &Engine,
    live: &Arc<LiveSession>,
    text: &str,
    images: Vec<ImageAttachment>,
    clear_auto_continue_paused: bool,
) -> Result<u64, SessionError> {
    let (_, turn_id, _, user_msg_seq, db_ms) = reserve_turn(
        engine,
        live,
        TurnKind::Chat,
        Some((text, images.clone())),
        None,
        clear_auto_continue_paused,
        false,
    )
    .await?;
    let engine_bg = engine.clone();
    let live_bg = Arc::clone(live);
    let owned_text = text.to_owned();
    tokio::spawn(async move {
        complete_cold_chat_turn(
            engine_bg,
            live_bg,
            turn_id,
            user_msg_seq,
            owned_text,
            images,
        )
        .await;
    });
    Ok(db_ms)
}

async fn complete_cold_chat_turn(
    engine: Engine,
    live: Arc<LiveSession>,
    turn_id: String,
    user_msg_seq: Option<u64>,
    text: String,
    images: Vec<ImageAttachment>,
) {
    let ensure_res = live.ensure_driver(&engine).await;
    let _action = live.action.lock().await;
    let (session_id, driver) = {
        let mut state = live.inner.lock().await;
        if state.turn_id.as_deref() != Some(turn_id.as_str()) {
            return;
        }
        state.cold_launching = false;
        (state.session.id.clone(), state.driver.clone())
    };
    let outcome = match (ensure_res, driver) {
        (Err(err), _) => Err(ProviderError::Process(err.to_string())),
        (Ok(()), None) => Err(ProviderError::Process("会话驱动未就绪".into())),
        (Ok(()), Some(driver)) => {
            let text = match user_msg_seq {
                Some(seq) => {
                    continuity::recover_disconnected_turn(&engine, &session_id, seq, &text).await
                }
                None => text,
            };
            driver.send_turn(TurnInput { text, images }).await
        }
    };
    let _ = finish_launch(&engine, &live, None, outcome).await;
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn begin_turn_with_kind(
    engine: &Engine,
    live: &LiveSession,
    kind: TurnKind,
    text: &str,
    images: Vec<ImageAttachment>,
    collab: Option<CollabDispatch>,
    record_user_message: bool,
    clear_auto_continue_paused: bool,
) -> Result<(Option<CollabTurn>, TurnLaunchTiming), SessionError> {
    let started_at = Instant::now();
    let images_count = images.len();
    let images_bytes: usize = images.iter().map(|img| img.data_base64.len()).sum();
    let user_payload = record_user_message.then(|| (text, images.clone()));
    let (driver, _, saved_collab, user_msg_seq, db_ms) = reserve_turn(
        engine,
        live,
        kind,
        user_payload,
        collab,
        clear_auto_continue_paused,
        true,
    )
    .await?;
    let driver = driver.ok_or_else(|| SessionError::Provider("会话驱动未就绪".into()))?;
    let session_id = live.inner.lock().await.session.id.clone();
    let send_text = if kind == TurnKind::Chat
        && let Some(seq) = user_msg_seq
    {
        continuity::recover_disconnected_turn(engine, &session_id, seq, text).await
    } else {
        text.to_owned()
    };
    let send_started = Instant::now();
    let outcome = driver
        .send_turn(TurnInput {
            text: send_text,
            images,
        })
        .await;
    let send_turn_ms = send_started.elapsed().as_millis() as u64;
    finish_launch(engine, live, saved_collab.as_ref(), outcome).await?;
    let total_ms = started_at.elapsed().as_millis() as u64;
    tracing::debug!(
        session_id = %session_id,
        ?kind,
        db_ms,
        send_turn_ms,
        total_ms,
        images_count,
        images_bytes,
        "launch_turn 回合启动完成"
    );
    Ok((
        saved_collab,
        TurnLaunchTiming {
            db_ms,
            send_turn_ms,
        },
    ))
}

/// 启动一轮上下文压缩，与普通轮次共享状态流转和失败回滚机制。
pub(super) async fn begin_compact(engine: &Engine, live: &LiveSession) -> Result<(), SessionError> {
    let (driver, _, _, _, _) =
        reserve_turn(engine, live, TurnKind::Compact, None, None, false, true).await?;
    let driver = driver.ok_or_else(|| SessionError::Provider("会话驱动未就绪".into()))?;
    let outcome = driver.compact().await;
    finish_launch(engine, live, None, outcome).await
}

async fn rollback_reserved_turn(live: &LiveSession, prev_session: &Session, prev_hold_queue: bool) {
    let mut state = live.inner.lock().await;
    state.session = prev_session.clone();
    state.dispatched = false;
    state.cold_launching = false;
    state.turn_id = None;
    state.turn_kind = None;
    state.turn_model_label = None;
    state.turn_provider = None;
    state.turn_started_at = None;
    state.wait_started_at = None;
    state.wait_accumulated_ms = 0;
    state.hold_queue = prev_hold_queue;
}

type ReservedTurn = (
    Option<Arc<dyn DriverSession>>,
    String,
    Option<CollabTurn>,
    Option<u64>,
    u64,
);

#[allow(clippy::too_many_arguments)]
async fn reserve_turn(
    engine: &Engine,
    live: &LiveSession,
    kind: TurnKind,
    user_payload: Option<(&str, Vec<ImageAttachment>)>,
    collab: Option<CollabDispatch>,
    clear_auto_continue_paused: bool,
    require_driver: bool,
) -> Result<ReservedTurn, SessionError> {
    let (driver, turn_id, session, prev_session, prev_hold_queue) = {
        let mut state = live.inner.lock().await;
        if state.session.archived {
            return Err(SessionError::Archived);
        }
        if is_busy(state.session.status) {
            return Err(SessionError::Busy);
        }
        let driver = state.driver.clone();
        if require_driver && driver.is_none() {
            return Err(SessionError::Provider("会话驱动未就绪".into()));
        }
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
        state.cold_launching = !require_driver;
        state.turn_id = Some(turn_id.clone());
        state.turn_kind = Some(kind);
        state.turn_model_label = Some(engine::format_model_label(&state.session));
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
    let mut events = Vec::with_capacity(if user_payload.is_some() { 3 } else { 2 });
    events.push(Event::SessionUpdated {
        session: Box::new(session.clone()),
    });
    if let Some((text, images)) = user_payload {
        events.push(Event::UserMessage {
            text: text.to_owned(),
            images,
        });
    }
    events.push(Event::TurnStarted {
        turn_id: turn_id.clone(),
        kind,
    });

    // 在单把 `publish_lock` 内以单事务原子落盘会话快照、按需解除暂停标记与启动事件，再顺序广播。
    let db_started = Instant::now();
    let (saved_collab, user_msg_seq) = {
        let guard = engine.publish_lock.lock().await;
        let envelopes = match engine
            .store
            .save_session_events_and_resume(&session, events, clear_auto_continue_paused)
            .await
            .map_err(engine::map_store)
        {
            Ok(envelopes) => envelopes,
            Err(err) => {
                drop(guard);
                rollback_reserved_turn(live, &prev_session, prev_hold_queue).await;
                return Err(err);
            }
        };
        let user_msg_seq = envelopes
            .iter()
            .find(|env| matches!(env.event, Event::UserMessage { .. }))
            .map(|env| env.seq);
        let started_seq = envelopes.last().map(|env| env.seq);
        if let Some(dispatch) = collab {
            let running = CollabTurn {
                turn_id: turn_id.clone(),
                parent_id: dispatch.parent_id,
                child_id: session_id.clone(),
                round: dispatch.round,
                status: CollabTurnStatus::Running,
                start_seq: started_seq,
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
                    for env in envelopes {
                        let _ = engine.events.send(env);
                    }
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
                    (Some(saved), user_msg_seq)
                }
                Err(err) => {
                    for env in envelopes {
                        let _ = engine.events.send(env);
                    }
                    drop(guard);
                    let Some(finished) = live.inner.lock().await.finish_turn_state(false, false)
                    else {
                        return Err(err);
                    };
                    let _ = engine::persist_and_publish(engine, &finished.session).await;
                    let _ = publish_turn_finished(
                        engine,
                        &finished,
                        false,
                        false,
                        Some(ErrorPayload::new(ErrorCode::TurnFailed, err.to_string())),
                        None,
                        None,
                    )
                    .await;
                    return Err(err);
                }
            }
        } else {
            for env in envelopes {
                let _ = engine.events.send(env);
            }
            (None, user_msg_seq)
        }
    };
    let db_ms = db_started.elapsed().as_millis() as u64;
    Ok((driver, turn_id, saved_collab, user_msg_seq, db_ms))
}

pub(super) async fn finish_launch(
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
    let _ = engine::persist_and_publish(engine, &finished.session).await;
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
        collab_meta,
    )
    .await;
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
            || state.turn_kind != Some(TurnKind::Chat)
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

/// 立即启动被提升的单条排队消息；若驱动拉起或启动失败则无损放回队首并广播队列。
pub(super) async fn launch_promoted_message(
    engine: &Engine,
    live: &Arc<LiveSession>,
    msg: QueuedMessage,
    is_top_level: bool,
) -> Result<(), SessionError> {
    if let Err(err) = live.ensure_driver(engine).await {
        restore_promoted_front(engine, live, msg).await;
        return Err(err);
    }
    if let Err(err) =
        begin_chat_turn(engine, live, &msg.text, msg.images.clone(), is_top_level).await
    {
        restore_promoted_front(engine, live, msg).await;
        return Err(err);
    }
    Ok(())
}

async fn restore_promoted_front(engine: &Engine, live: &LiveSession, msg: QueuedMessage) {
    let (sid, queue) = {
        let mut state = live.inner.lock().await;
        state.queue.push_front(msg);
        (state.session.id.clone(), queue_snapshot(&state.queue))
    };
    let _ = engine::publish(engine, Some(&sid), Event::QueueUpdated { queue }).await;
}
