//! 驱动事件泵：消费底层 `DriverEvent`，按短窗口聚合流式增量并持久化广播。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ApprovalRequest, ErrorCode, ErrorPayload, Event, QuestionOption, QuestionRequest,
    SessionStatus, TurnUsage,
};
use mesh_providers::DriverEvent;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{LiveSession, is_busy, queue_snapshot};
use crate::sessions::turn::{begin_turn, format_model_label, publish_session};

/// 流式文字/思考增量合并窗口（~50 FPS），兼顾低延迟流式感与低 SQLite 写放大。
const DELTA_FLUSH_WINDOW: Duration = Duration::from_millis(20);
/// 单批增量达到上限立即落盘，避免大块输出积压。
const DELTA_FLUSH_BYTES: usize = 2048;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeltaKind {
    Text,
    Thinking,
}

#[derive(Default)]
struct DeltaBatch {
    kind: Option<DeltaKind>,
    buf: String,
    deadline: Option<Instant>,
}

impl DeltaBatch {
    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    fn take_event(&mut self) -> Option<Event> {
        let kind = self.kind.take()?;
        self.deadline = None;
        let text = std::mem::take(&mut self.buf);
        if text.is_empty() {
            return None;
        }
        Some(match kind {
            DeltaKind::Text => Event::TextDelta { text },
            DeltaKind::Thinking => Event::ThinkingDelta { text },
        })
    }

    fn push(&mut self, kind: DeltaKind, text: &str) {
        if self.kind.is_none() {
            self.kind = Some(kind);
            self.deadline = Some(Instant::now() + DELTA_FLUSH_WINDOW);
        }
        self.buf.push_str(text);
    }
}

/// 持续消费单个活跃驱动会话的事件流，直到驱动关闭。
pub(super) async fn run_pump(
    mut rx: mpsc::UnboundedReceiver<DriverEvent>,
    engine: Engine,
    live: Arc<LiveSession>,
    generation: u64,
) {
    let mut batch = DeltaBatch::default();
    loop {
        tokio::select! {
            biased;
            _ = wait_deadline(batch.deadline) => {
                flush_batch(&engine, &live, &mut batch).await;
            }
            next = rx.recv() => {
                let Some(event) = next else {
                    flush_batch(&engine, &live, &mut batch).await;
                    break;
                };
                if let Some((kind, text)) = as_delta(&event) {
                    if batch.kind.is_some_and(|cur| cur != kind) {
                        flush_batch(&engine, &live, &mut batch).await;
                    }
                    batch.push(kind, text);
                    if batch.buf.len() >= DELTA_FLUSH_BYTES {
                        flush_batch(&engine, &live, &mut batch).await;
                    }
                    continue;
                }
                flush_batch(&engine, &live, &mut batch).await;
                let _action = live.action.lock().await;
                if live.inner.lock().await.driver_gen != generation {
                    return;
                }
                if let Err(err) = handle_event(&engine, &live, event).await {
                    tracing::warn!("处理驱动事件失败: {err}");
                }
            }
        }
    }
    let _action = live.action.lock().await;
    if let Err(err) = on_driver_closed(&engine, &live, generation).await {
        tracing::warn!("处理驱动关闭失败: {err}");
    }
}

fn as_delta(event: &DriverEvent) -> Option<(DeltaKind, &str)> {
    match event {
        DriverEvent::TextDelta { text } => Some((DeltaKind::Text, text.as_str())),
        DriverEvent::ThinkingDelta { text } => Some((DeltaKind::Thinking, text.as_str())),
        _ => None,
    }
}

async fn wait_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

async fn flush_batch(engine: &Engine, live: &LiveSession, batch: &mut DeltaBatch) {
    if batch.is_empty() {
        return;
    }
    if let Some(event) = batch.take_event()
        && let Err(err) = relay(engine, live, event).await
    {
        tracing::warn!("刷新流式增量失败: {err}");
    }
}

async fn handle_event(
    engine: &Engine,
    live: &LiveSession,
    event: DriverEvent,
) -> Result<(), SessionError> {
    match event {
        DriverEvent::ProcessStateChanged { alive } => on_process_state(engine, live, alive).await,
        DriverEvent::ExternalId { external_id } => {
            apply_external_id(engine, live, external_id).await
        }
        DriverEvent::SessionReset { reason } => on_session_reset(engine, live, reason).await,
        DriverEvent::TextDelta { text } => relay(engine, live, Event::TextDelta { text }).await,
        DriverEvent::ThinkingDelta { text } => {
            relay(engine, live, Event::ThinkingDelta { text }).await
        }
        DriverEvent::ToolStarted {
            call_id,
            name,
            input_summary,
        } => {
            relay(
                engine,
                live,
                Event::ToolStarted {
                    call_id,
                    name,
                    input_summary,
                },
            )
            .await
        }
        DriverEvent::ToolFinished {
            call_id,
            ok,
            output_summary,
        } => {
            relay(
                engine,
                live,
                Event::ToolFinished {
                    call_id,
                    ok,
                    output_summary,
                },
            )
            .await
        }
        DriverEvent::ApprovalRequested {
            approval_id,
            tool_name,
            summary,
            detail,
        } => on_approval(engine, live, approval_id, tool_name, summary, detail).await,
        DriverEvent::QuestionRequested {
            question_id,
            prompt,
            options,
        } => on_question(engine, live, question_id, prompt, options).await,
        DriverEvent::ContextUpdated { used, limit } => on_context(engine, live, used, limit).await,
        DriverEvent::TurnFinished {
            ok,
            interrupted,
            error,
            usage,
        } => on_turn_finished(engine, live, ok, interrupted, error, usage).await,
    }
}

async fn relay(engine: &Engine, live: &LiveSession, event: Event) -> Result<(), SessionError> {
    let session_id = live.inner.lock().await.session.id.clone();
    engine::publish(engine, Some(&session_id), event).await?;
    Ok(())
}

async fn on_process_state(
    engine: &Engine,
    live: &LiveSession,
    alive: bool,
) -> Result<(), SessionError> {
    let session = {
        let mut state = live.inner.lock().await;
        if state.session.process_alive == alive {
            return Ok(());
        }
        state.session.process_alive = alive;
        if alive {
            let now = now_ms();
            state.driver_started_at = Some(now);
            state.last_active_at = now;
        } else {
            state.driver_started_at = None;
        }
        state.session.clone()
    };
    publish_session(engine, &session).await
}

async fn apply_external_id(
    engine: &Engine,
    live: &LiveSession,
    external_id: String,
) -> Result<(), SessionError> {
    let session = {
        let mut state = live.inner.lock().await;
        state.session.external_id = Some(external_id);
        state.session.updated_at = now_ms();
        state.session.clone()
    };
    engine::persist(engine, &session).await?;
    publish_session(engine, &session).await
}

/// 底层 CLI 续聊失败并新建空白会话时，自动重建交接上下文供下一轮无损延续，杜绝静默失忆。
async fn on_session_reset(
    engine: &Engine,
    live: &LiveSession,
    reason: String,
) -> Result<(), SessionError> {
    tracing::warn!(%reason, "底层会话已重建，自动生成交接上下文以防失忆");
    let sid = live.inner.lock().await.session.id.clone();
    let rebuilt = crate::sessions::handoff::build_handoff_context(engine, &sid)
        .await
        .ok()
        .flatten()
        .map(|(prompt, _)| prompt);
    let session = {
        let mut state = live.inner.lock().await;
        if let Some(prompt) = rebuilt {
            state.pending_handoff.get_or_insert(prompt);
            state.handoff_checked = true;
        }
        state.session.context_used = None;
        state.session.updated_at = now_ms();
        state.session.clone()
    };
    engine::persist(engine, &session).await?;
    publish_session(engine, &session).await
}

async fn on_approval(
    engine: &Engine,
    live: &LiveSession,
    approval_id: String,
    tool_name: String,
    summary: String,
    detail: Option<String>,
) -> Result<(), SessionError> {
    let (session, request) = {
        let mut state = live.inner.lock().await;
        let request = ApprovalRequest {
            id: approval_id,
            session_id: state.session.id.clone(),
            tool_name,
            summary,
            detail,
            created_at: now_ms(),
        };
        state.pending.push(request.clone());
        state.mark_wait_start();
        state.session.status = SessionStatus::WaitingApproval;
        state.session.updated_at = now_ms();
        (state.session.clone(), request)
    };
    engine::persist(engine, &session).await?;
    let session_id = session.id.clone();
    engine::publish(
        engine,
        Some(&session_id),
        Event::ApprovalRequested { request },
    )
    .await?;
    publish_session(engine, &session).await
}

async fn on_question(
    engine: &Engine,
    live: &LiveSession,
    question_id: String,
    prompt: String,
    options: Vec<QuestionOption>,
) -> Result<(), SessionError> {
    let (session, request) = {
        let mut state = live.inner.lock().await;
        let request = QuestionRequest {
            id: question_id,
            session_id: state.session.id.clone(),
            prompt,
            options,
            created_at: now_ms(),
        };
        state.pending_questions.push(request.clone());
        state.mark_wait_start();
        state.session.status = SessionStatus::WaitingApproval;
        state.session.updated_at = now_ms();
        (state.session.clone(), request)
    };
    engine::persist(engine, &session).await?;
    let session_id = session.id.clone();
    engine::publish(
        engine,
        Some(&session_id),
        Event::QuestionRequested { request },
    )
    .await?;
    publish_session(engine, &session).await
}

async fn on_context(
    engine: &Engine,
    live: &LiveSession,
    used: u64,
    limit: Option<u64>,
) -> Result<(), SessionError> {
    let session = {
        let mut state = live.inner.lock().await;
        state.session.context_used = Some(used);
        if let Some(window) = limit.filter(|&n| n > 0) {
            state.session.context_limit = window;
        }
        state.session.updated_at = now_ms();
        state.session.clone()
    };
    engine::persist(engine, &session).await?;
    engine::publish(
        engine,
        Some(&session.id),
        Event::ContextUpdated {
            used,
            limit: session.context_limit,
        },
    )
    .await?;
    publish_session(engine, &session).await
}

async fn on_turn_finished(
    engine: &Engine,
    live: &LiveSession,
    ok: bool,
    interrupted: bool,
    error: Option<ErrorPayload>,
    usage: Option<TurnUsage>,
) -> Result<(), SessionError> {
    let error =
        (!ok && !interrupted).then(|| error.unwrap_or_else(|| ErrorCode::TurnFailed.into()));
    let (
        session,
        turn_id,
        turn_model_label,
        turn_provider,
        duration_ms,
        wait_ms,
        next,
        queue,
        should_detach,
        reset_failed_handoff_driver,
    ) = {
        let mut state = live.inner.lock().await;
        state.pending.clear();
        state.pending_questions.clear();
        let mut reset_failed_handoff_driver = false;
        if ok {
            state.in_flight_handoff = None;
        } else if let Some(ctx) = state.in_flight_handoff.take() {
            state.pending_handoff.get_or_insert(ctx);
            // 若新会话已落盘 external_id 但首轮交接失败/被打断，必须重置 external_id 并停旧进程，避免重试时二次重复注入交接全文。
            if state.session.external_id.is_some() {
                state.session.external_id = None;
                reset_failed_handoff_driver = true;
            }
        }
        let turn_id = state.turn_id.take().unwrap_or_else(|| "turn".to_owned());
        let turn_model_label = state
            .turn_model_label
            .take()
            .unwrap_or_else(|| format_model_label(&state.session));
        let turn_provider = state.turn_provider.take().unwrap_or(state.session.provider);
        let (duration_ms, wait_ms) = state.take_turn_timing();
        let hold = state.hold_queue;
        state.hold_queue = false;
        state.session.status = if state.session.archived {
            SessionStatus::Archived
        } else if ok || interrupted {
            SessionStatus::Idle
        } else {
            SessionStatus::Error
        };
        state.session.updated_at = now_ms();
        state.last_activity = std::time::Instant::now();
        let next = if hold || state.session.archived {
            None
        } else {
            state.queue.pop_front().map(|item| (item.text, item.images))
        };
        let queue = queue_snapshot(&state.queue);
        let should_detach = state.session.archived;
        (
            state.session.clone(),
            turn_id,
            turn_model_label,
            turn_provider,
            duration_ms,
            wait_ms,
            next,
            queue,
            should_detach,
            reset_failed_handoff_driver,
        )
    };
    engine::persist(engine, &session).await?;
    let session_id = session.id.clone();
    publish_session(engine, &session).await?;
    engine::publish(
        engine,
        Some(&session_id),
        Event::TurnFinished {
            turn_id,
            ok,
            interrupted,
            error,
            duration_ms,
            wait_ms,
            model: Some(turn_model_label),
            provider: Some(turn_provider),
            account_id: session.account_id.clone(),
            usage,
        },
    )
    .await?;
    if reset_failed_handoff_driver {
        live.force_stop().await;
    }
    if should_detach {
        live.detach_if_idle_locked(engine, None).await;
        return Ok(());
    }
    if let Some((text, images)) = next {
        engine::publish(engine, Some(&session_id), Event::QueueUpdated { queue }).await?;
        begin_turn(engine, live, &text, images).await?;
    }
    Ok(())
}

async fn on_driver_closed(
    engine: &Engine,
    live: &LiveSession,
    generation: u64,
) -> Result<(), SessionError> {
    let outcome = {
        let mut state = live.inner.lock().await;
        if state.driver_gen != generation {
            return Ok(());
        }
        state.driver = None;
        state.driver_started_at = None;
        let was_alive = state.session.process_alive;
        state.session.process_alive = false;
        if !is_busy(state.session.status) {
            if !was_alive {
                return Ok(());
            }
            state.session.updated_at = now_ms();
            (state.session.clone(), None)
        } else {
            state.pending.clear();
            state.pending_questions.clear();
            if let Some(ctx) = state.in_flight_handoff.take() {
                state.pending_handoff.get_or_insert(ctx);
            }
            let turn_id = state.turn_id.take().unwrap_or_else(|| "turn".to_owned());
            let (duration_ms, wait_ms) = state.take_turn_timing();
            state.session.status = SessionStatus::Error;
            state.session.updated_at = now_ms();
            (state.session.clone(), Some((turn_id, duration_ms, wait_ms)))
        }
    };
    let (session, active_turn) = outcome;
    engine::persist(engine, &session).await?;
    publish_session(engine, &session).await?;
    let Some((turn_id, duration_ms, wait_ms)) = active_turn else {
        return Ok(());
    };
    let finished = Event::TurnFinished {
        turn_id,
        ok: false,
        interrupted: false,
        error: Some(ErrorCode::AgentExited.into()),
        duration_ms,
        wait_ms,
        model: Some(format_model_label(&session)),
        provider: Some(session.provider),
        account_id: session.account_id.clone(),
        usage: None,
    };
    engine::publish(engine, Some(&session.id), finished).await?;
    Ok(())
}
