//! 轮次与上下文压缩启动、异步冷启动预热、启动失败回滚与排队插话管理。

use std::sync::Arc;
use std::time::Instant;

use mesh_protocol::{
    CollabTurn, CollabTurnStatus, ContextResetKind, ErrorCode, ErrorPayload, Event,
    ImageAttachment, Session, SessionStatus, TurnKind, TurnUsage,
};
use mesh_providers::{DriverSession, ProviderError, TurnInput};
use uuid::Uuid;

use crate::sessions::SessionError;
use crate::sessions::collab::{
    CollabDispatch, CollabFinish, publish_collab_turn_locked, publish_turn_finished,
};
use crate::sessions::continuity;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{FinishedTurn, LiveSession, is_busy, provider_err};
use crate::sessions::records::title_from_message;
use crate::sessions::telemetry::{ActiveTurn, context_boundary};

/// 单轮启动各阶段耗时（毫秒），供 `send_message` 与回合启动诊断日志汇总。
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct TurnLaunchTiming {
    pub db_ms: u64,
    pub send_turn_ms: u64,
}

mod queue;

pub(super) use queue::{enqueue, launch_promoted_message, settle_after_turn, try_steer};

/// 只有入库前失败才允许将消息放回；已提交的启动失败必须收尾并继续下一项。
enum LaunchError {
    BeforeCommit(SessionError),
    Committed(SessionError),
}

impl From<SessionError> for LaunchError {
    fn from(err: SessionError) -> Self {
        Self::BeforeCommit(err)
    }
}

async fn after_launch<T>(
    engine: &Engine,
    live: &Arc<LiveSession>,
    result: Result<T, LaunchError>,
) -> Result<T, SessionError> {
    match result {
        Ok(value) => Ok(value),
        Err(LaunchError::BeforeCommit(err)) => Err(err),
        Err(LaunchError::Committed(err)) => {
            if let Err(next) = settle_after_turn(engine, live).await {
                tracing::warn!("启动失败后续跑队列出错：{next}");
            }
            Err(err)
        }
    }
}

/// 启动用户触发的新一轮对话，并在同一事务内按需解除顶层会话的协作自动继续暂停标记。
pub(super) async fn begin_chat_turn(
    engine: &Engine,
    live: &Arc<LiveSession>,
    text: &str,
    images: Vec<ImageAttachment>,
    clear_auto_continue_paused: bool,
) -> Result<TurnLaunchTiming, SessionError> {
    let result = begin_turn_with_kind(
        engine,
        live,
        TurnKind::Chat,
        text,
        images,
        None,
        true,
        clear_auto_continue_paused,
    )
    .await;
    let (_, timing) = after_launch(engine, live, result).await?;
    Ok(timing)
}

/// 启动一轮 Hub 系统唤醒回合（独立定时器/后台任务完工沿用原行为，不覆盖未命名会话标题）。
pub(super) async fn begin_system_turn(
    engine: &Engine,
    live: &Arc<LiveSession>,
    text: &str,
) -> Result<(), SessionError> {
    let result = begin_turn_with_kind(
        engine,
        live,
        TurnKind::System,
        text,
        Vec::new(),
        None,
        true,
        false,
    )
    .await;
    after_launch(engine, live, result).await?;
    Ok(())
}

/// 启动一轮协作自动继续回合：仅将有界内部提示送交驱动，绝不落盘或广播 `Event::UserMessage`，保留主 Agent 实际回复。
pub(super) async fn begin_collab_continue_turn(
    engine: &Engine,
    live: &Arc<LiveSession>,
    text: &str,
) -> Result<(), SessionError> {
    let result = begin_turn_with_kind(
        engine,
        live,
        TurnKind::System,
        text,
        Vec::new(),
        None,
        false,
        false,
    )
    .await;
    after_launch(engine, live, result).await?;
    Ok(())
}

/// 启动一轮父派工协作回合，并返回已落盘的 `CollabTurn`（启动失败时确保不遗留 `Running`）。
pub(super) async fn begin_collab_turn(
    engine: &Engine,
    live: &Arc<LiveSession>,
    kind: TurnKind,
    text: &str,
    dispatch: CollabDispatch,
) -> Result<CollabTurn, SessionError> {
    let result = begin_turn_with_kind(
        engine,
        live,
        kind,
        text,
        Vec::new(),
        Some(dispatch),
        true,
        false,
    )
    .await;
    let (saved, _) = after_launch(engine, live, result).await?;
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
    let result = reserve_turn(
        engine,
        live,
        TurnKind::Chat,
        Some((text, images.clone())),
        None,
        clear_auto_continue_paused,
        false,
    )
    .await;
    let (_, turn_id, _, user_msg_seq, db_ms) = after_launch(engine, live, result).await?;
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
        if state.turn_id() != Some(turn_id.as_str()) {
            // 冷启动打断时驱动可能尚未完成安装，补收回此后才就绪的过期配置。
            let dirty = state.mcp_dirty;
            drop(state);
            if dirty {
                live.detach_if_idle_locked(&engine, None).await;
            }
            return;
        }
        if let Some(turn) = state.current_turn.as_mut() {
            turn.cold_launching = false;
        }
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
    let result = finish_launch(&engine, &live, None, outcome).await;
    let _ = after_launch(&engine, &live, result).await;
}

#[allow(clippy::too_many_arguments)]
async fn begin_turn_with_kind(
    engine: &Engine,
    live: &LiveSession,
    kind: TurnKind,
    text: &str,
    images: Vec<ImageAttachment>,
    collab: Option<CollabDispatch>,
    record_user_message: bool,
    clear_auto_continue_paused: bool,
) -> Result<(Option<CollabTurn>, TurnLaunchTiming), LaunchError> {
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
    let session_id = live.inner.lock().await.session.id.clone();
    let send_text = if kind == TurnKind::Chat
        && let Some(seq) = user_msg_seq
    {
        continuity::recover_disconnected_turn(engine, &session_id, seq, text).await
    } else {
        text.to_owned()
    };
    let send_started = Instant::now();
    let outcome = match driver {
        Some(driver) => {
            driver
                .send_turn(TurnInput {
                    text: send_text,
                    images,
                })
                .await
        }
        None => Err(ProviderError::Process("会话驱动未就绪".into())),
    };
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
pub(super) async fn begin_compact(
    engine: &Engine,
    live: &Arc<LiveSession>,
) -> Result<(), SessionError> {
    let result = reserve_turn(engine, live, TurnKind::Compact, None, None, false, true).await;
    let (driver, _, _, _, _) = after_launch(engine, live, result).await?;
    let outcome = match driver {
        Some(driver) => driver.compact().await,
        None => Err(ProviderError::Process("会话驱动未就绪".into())),
    };
    let result = finish_launch(engine, live, None, outcome).await;
    after_launch(engine, live, result).await
}

async fn rollback_reserved_turn(live: &LiveSession, prev_session: &Session, prev_hold_queue: bool) {
    let mut state = live.inner.lock().await;
    state.session = prev_session.clone();
    state.advance_rev();
    state.current_turn = None;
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
) -> Result<ReservedTurn, LaunchError> {
    let mut gate = live.persist_gate.lock().await;
    let (driver, turn_id, (rev, session), prev_session, prev_hold_queue) = {
        let mut state = live.inner.lock().await;
        if state.session.archived {
            return Err(SessionError::Archived.into());
        }
        if is_busy(state.session.status) {
            return Err(SessionError::Busy.into());
        }
        let driver = state.driver.clone();
        if require_driver && driver.is_none() {
            return Err(SessionError::Provider("会话驱动未就绪".into()).into());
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
        state.current_turn = Some(ActiveTurn::new(
            turn_id.clone(),
            kind,
            &state.session,
            collab.is_some(),
            !require_driver,
        ));
        if kind == TurnKind::Chat && collab.is_none() {
            state.hold_queue = false;
        }
        state.session.status = SessionStatus::Running;
        state.session.unread = false;
        state.session.updated_at = now_ms();
        (
            driver,
            turn_id,
            state.snapshot(),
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
                return Err(err.into());
            }
        };
        *gate = rev;
        drop(gate);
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
                    let error = ErrorPayload::new(ErrorCode::TurnFailed, err.to_string());
                    fail_committed_launch(engine, live, None, error).await;
                    return Err(LaunchError::Committed(err));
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

async fn finish_launch(
    engine: &Engine,
    live: &LiveSession,
    collab: Option<&CollabTurn>,
    outcome: Result<(), ProviderError>,
) -> Result<(), LaunchError> {
    let Err(err) = outcome else {
        return Ok(());
    };
    let error = ErrorPayload::new(ErrorCode::ProviderUnavailable, err.to_string());
    fail_committed_launch(engine, live, collab, error).await;
    Err(LaunchError::Committed(provider_err(err)))
}

/// 回合终态参数（`TurnFinished` 事件载荷）。
pub(super) struct TurnOutcome {
    pub ok: bool,
    pub interrupted: bool,
    pub error: Option<ErrorPayload>,
    pub usage: Option<TurnUsage>,
}

/// 回合收尾公共序列：落盘会话快照（压缩轮按需补边界）并广播 `TurnFinished`。
/// 落盘与广播各自尝试、互不阻断，返回首个错误；调用方负责后续排队续跑。
pub(super) async fn settle_turn(
    engine: &Engine,
    live: &LiveSession,
    finished: &FinishedTurn,
    outcome: TurnOutcome,
    collab: Option<CollabFinish<'_>>,
) -> Result<(), SessionError> {
    let boundary = finished
        .emit_compact_boundary
        .then(|| context_boundary(ContextResetKind::Compact));
    let saved = live
        .persist_snapshot(engine, finished.rev, &finished.session, boundary)
        .await;
    let published = publish_turn_finished(
        engine,
        finished,
        outcome.ok,
        outcome.interrupted,
        outcome.error,
        outcome.usage,
        collab,
    )
    .await;
    saved?;
    published?;
    Ok(())
}

async fn fail_committed_launch(
    engine: &Engine,
    live: &LiveSession,
    collab: Option<&CollabTurn>,
    error: ErrorPayload,
) {
    let Some(finished) = live.inner.lock().await.finish_turn_state(false, false) else {
        return;
    };
    let collab_meta = collab.map(|c| CollabFinish {
        parent_id: c.parent_id.as_str(),
        force_handled: true,
        fallback_end_seq: c.start_seq,
    });
    let outcome = TurnOutcome {
        ok: false,
        interrupted: false,
        error: Some(error),
        usage: None,
    };
    if let Err(err) = settle_turn(engine, live, &finished, outcome, collab_meta).await {
        tracing::warn!("启动失败后收尾回合出错：{err}");
    }
}
