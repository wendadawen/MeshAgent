//! 轮次与上下文压缩启动、异步冷启动预热、启动失败回滚与排队插话管理。

use std::sync::Arc;
use std::time::Instant;

use mesh_protocol::{
    CollabTurn, ContextResetKind, ErrorCode, ErrorPayload, ImageAttachment, TurnKind, TurnUsage,
};
use mesh_providers::{ProviderError, TurnInput};

use crate::sessions::SessionError;
use crate::sessions::collab::{CollabDispatch, CollabFinish, publish_turn_finished};
use crate::sessions::continuity;
use crate::sessions::engine::Engine;
use crate::sessions::live::{FinishedTurn, LiveSession, provider_err};
use crate::sessions::telemetry::context_boundary;

/// 单轮启动各阶段耗时（毫秒），供 `send_message` 与回合启动诊断日志汇总。
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct TurnLaunchTiming {
    pub db_ms: u64,
    pub send_turn_ms: u64,
}

mod queue;
mod reserve;

pub(super) use queue::{enqueue, launch_promoted_message, settle_after_turn, try_steer};
use reserve::{ReserveSpec, Reserved, reserve_turn};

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
    let spec = TurnSpec {
        kind: TurnKind::Chat,
        text,
        images,
        collab: None,
        record_user_message: true,
        clear_auto_continue_paused,
    };
    let result = begin_turn_with_kind(engine, live, spec).await;
    let (_, timing) = after_launch(engine, live, result).await?;
    Ok(timing)
}

/// 启动一轮 Hub 系统唤醒回合（独立定时器/后台任务完工沿用原行为，不覆盖未命名会话标题）。
pub(super) async fn begin_system_turn(
    engine: &Engine,
    live: &Arc<LiveSession>,
    text: &str,
) -> Result<(), SessionError> {
    let spec = TurnSpec {
        kind: TurnKind::System,
        text,
        images: Vec::new(),
        collab: None,
        record_user_message: true,
        clear_auto_continue_paused: false,
    };
    let result = begin_turn_with_kind(engine, live, spec).await;
    after_launch(engine, live, result).await?;
    Ok(())
}

/// 启动一轮协作自动继续回合：仅将有界内部提示送交驱动，绝不落盘或广播 `Event::UserMessage`，保留主 Agent 实际回复。
pub(super) async fn begin_collab_continue_turn(
    engine: &Engine,
    live: &Arc<LiveSession>,
    text: &str,
) -> Result<(), SessionError> {
    let spec = TurnSpec {
        kind: TurnKind::System,
        text,
        images: Vec::new(),
        collab: None,
        record_user_message: false,
        clear_auto_continue_paused: false,
    };
    let result = begin_turn_with_kind(engine, live, spec).await;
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
    let spec = TurnSpec {
        kind,
        text,
        images: Vec::new(),
        collab: Some(dispatch),
        record_user_message: true,
        clear_auto_continue_paused: false,
    };
    let result = begin_turn_with_kind(engine, live, spec).await;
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
        ReserveSpec {
            kind: TurnKind::Chat,
            user_payload: Some((text, images.clone())),
            collab: None,
            clear_auto_continue_paused,
            require_driver: false,
        },
    )
    .await;
    let Reserved {
        turn_id,
        user_msg_seq,
        db_ms,
        ..
    } = after_launch(engine, live, result).await?;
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
    if let Err(err) = after_launch(&engine, &live, result).await {
        tracing::warn!(session_id = %session_id, "冷启动回合投递失败: {err}");
    }
}

/// 同步启动一轮的参数：回合种类、送交驱动的文本与附件，以及落盘/协作/暂停标记等策略位。
struct TurnSpec<'a> {
    kind: TurnKind,
    text: &'a str,
    images: Vec<ImageAttachment>,
    collab: Option<CollabDispatch>,
    /// 是否落盘并广播 `UserMessage`（协作自动继续提示仅送交驱动，不展示为用户消息）。
    record_user_message: bool,
    clear_auto_continue_paused: bool,
}

async fn begin_turn_with_kind(
    engine: &Engine,
    live: &LiveSession,
    spec: TurnSpec<'_>,
) -> Result<(Option<CollabTurn>, TurnLaunchTiming), LaunchError> {
    let TurnSpec {
        kind,
        text,
        images,
        collab,
        record_user_message,
        clear_auto_continue_paused,
    } = spec;
    let started_at = Instant::now();
    let images_count = images.len();
    let images_bytes: usize = images.iter().map(|img| img.data_base64.len()).sum();
    let user_payload = record_user_message.then(|| (text, images.clone()));
    let Reserved {
        driver,
        collab: saved_collab,
        user_msg_seq,
        db_ms,
        ..
    } = reserve_turn(
        engine,
        live,
        ReserveSpec {
            kind,
            user_payload,
            collab,
            clear_auto_continue_paused,
            require_driver: true,
        },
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
    let spec = ReserveSpec {
        kind: TurnKind::Compact,
        user_payload: None,
        collab: None,
        clear_auto_continue_paused: false,
        require_driver: true,
    };
    let result = reserve_turn(engine, live, spec).await;
    let Reserved { driver, .. } = after_launch(engine, live, result).await?;
    let outcome = match driver {
        Some(driver) => driver.compact().await,
        None => Err(ProviderError::Process("会话驱动未就绪".into())),
    };
    let result = finish_launch(engine, live, None, outcome).await;
    after_launch(engine, live, result).await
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
    let published = publish_turn_finished(engine, finished, outcome, collab).await;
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
    let finished = {
        let mut state = live.inner.lock().await;
        // 启动失败不应吞掉上一轮遗留的异步提问（`deferred`），收尾后原样恢复以便用户再次作答。
        let kept: Vec<_> = state
            .pending_questions
            .iter()
            .filter(|q| q.deferred)
            .cloned()
            .collect();
        let finished = state.finish_turn_state(false, false);
        if finished.is_some() {
            state.pending_questions = kept;
        }
        finished
    };
    let Some(finished) = finished else {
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
