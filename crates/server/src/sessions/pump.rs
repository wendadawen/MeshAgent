//! 驱动事件泵：消费底层 `DriverEvent`，按短窗口聚合流式增量并持久化广播。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ApprovalRequest, ContextResetKind, ErrorCode, ErrorPayload, Event, PermissionMode,
    QuestionItem, QuestionOption, QuestionRequest, SessionStatus, TurnUsage,
};
use mesh_providers::DriverEvent;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{LiveSession, is_busy, queue_snapshot};
use crate::sessions::telemetry::{context_boundary, on_context, settle_cost};
use crate::sessions::turn::{begin_system_turn, begin_turn};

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
                if !flush_batch(&engine, &live, &mut batch, generation).await {
                    return;
                }
            }
            next = rx.recv() => {
                let Some(event) = next else {
                    if !flush_batch(&engine, &live, &mut batch, generation).await {
                        return;
                    }
                    break;
                };
                if let Some((kind, text)) = as_delta(&event) {
                    if batch.kind.is_some_and(|cur| cur != kind)
                        && !flush_batch(&engine, &live, &mut batch, generation).await
                    {
                        return;
                    }
                    batch.push(kind, text);
                    if batch.buf.len() >= DELTA_FLUSH_BYTES
                        && !flush_batch(&engine, &live, &mut batch, generation).await
                    {
                        return;
                    }
                    continue;
                }
                if !flush_batch(&engine, &live, &mut batch, generation).await {
                    return;
                }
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

/// 在持有 `live.action` 并核对 `driver_gen == generation` 下刷出流式增量，杜绝旧进程残留增量污染 `/clear` 或切换后的新会话。
async fn flush_batch(
    engine: &Engine,
    live: &LiveSession,
    batch: &mut DeltaBatch,
    generation: u64,
) -> bool {
    if batch.is_empty() {
        return true;
    }
    let Some(event) = batch.take_event() else {
        return true;
    };
    let _action = live.action.lock().await;
    if live.inner.lock().await.driver_gen != generation {
        return false;
    }
    if let Err(err) = relay(engine, live, event).await {
        tracing::warn!("刷新流式增量失败: {err}");
    }
    true
}

pub(super) async fn apply_startup_events(
    engine: &Engine,
    live: &Arc<LiveSession>,
    rx: &mut mpsc::UnboundedReceiver<DriverEvent>,
) -> Result<(), SessionError> {
    while let Ok(event) = rx.try_recv() {
        handle_event(engine, live, event).await?;
    }
    Ok(())
}

async fn handle_event(
    engine: &Engine,
    live: &Arc<LiveSession>,
    event: DriverEvent,
) -> Result<(), SessionError> {
    match event {
        DriverEvent::ProcessStateChanged { alive } => on_process_state(engine, live, alive).await,
        DriverEvent::ExternalId { external_id } => {
            apply_external_id(engine, live, external_id).await
        }
        DriverEvent::SessionReset { reason } => on_session_reset(engine, live, reason).await,
        DriverEvent::NativeAgentsUpdated { agents } => {
            if live.inner.lock().await.turn_id.is_some() {
                relay(engine, live, Event::NativeAgentsUpdated { agents }).await?;
            }
            Ok(())
        }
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
            input_summary,
        } => {
            relay(
                engine,
                live,
                Event::ToolFinished {
                    call_id,
                    ok,
                    output_summary,
                    input_summary,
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
            items,
            deferred,
        } => on_question(engine, live, question_id, prompt, options, items, deferred).await,
        DriverEvent::ContextUpdated { used, limit } => {
            on_context(engine, live, Some(used), limit, None).await
        }
        DriverEvent::ContextWindow { limit } => {
            on_context(engine, live, None, Some(limit), None).await
        }
        DriverEvent::ContextCompacted => {
            on_context(engine, live, None, None, Some(ContextResetKind::Compact)).await
        }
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
            state.mark_active(now);
        } else {
            state.driver_started_at = None;
        }
        state.session.clone()
    };
    engine::publish_session(engine, &session).await
}

async fn apply_external_id(
    engine: &Engine,
    live: &LiveSession,
    external_id: String,
) -> Result<(), SessionError> {
    let (session, replaced) = {
        let mut state = live.inner.lock().await;
        let replaced = state
            .session
            .external_id
            .as_ref()
            .is_some_and(|id| id != &external_id);
        state.session.external_id = Some(external_id);
        if replaced {
            state.session.context_used = None;
        }
        state.session.updated_at = now_ms();
        (state.session.clone(), replaced)
    };
    engine::persist(engine, &session).await?;
    if replaced {
        relay(engine, live, context_boundary(ContextResetKind::Switch)).await?;
    }
    engine::publish_session(engine, &session).await
}

/// 底层 CLI 续聊失败并新建空白会话时，自动重建交接上下文供下一轮无损延续，杜绝静默失忆。
async fn on_session_reset(
    engine: &Engine,
    live: &LiveSession,
    reason: String,
) -> Result<(), SessionError> {
    tracing::warn!(%reason, "底层会话已重建，自动生成交接上下文以防失忆");
    let session = {
        let mut state = live.inner.lock().await;
        state.session.handoff_after_seq = Some(0);
        state.pending_handoff = None;
        state.in_flight_handoff = None;
        state.session.external_id = None;
        state.session.context_used = None;
        state.session.updated_at = now_ms();
        state.session.clone()
    };
    engine::persist(engine, &session).await?;
    relay(engine, live, context_boundary(ContextResetKind::Switch)).await?;
    engine::publish_session(engine, &session).await
}

async fn on_approval(
    engine: &Engine,
    live: &LiveSession,
    approval_id: String,
    tool_name: String,
    summary: String,
    detail: Option<String>,
) -> Result<(), SessionError> {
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
        let driver = live.inner.lock().await.driver.clone();
        if let Some(driver) = driver {
            let _ = driver
                .respond_approval(&approval_id, mesh_protocol::ApprovalDecision::Allow)
                .await;
        }
        return Ok(());
    }
    let has_team_router = engine.extra_mcps.read().await.is_some();
    let (session, request) = {
        let mut state = live.inner.lock().await;
        let awaiting_parent = has_team_router
            && state.session.parent_id.is_some()
            && state.session.permission == PermissionMode::Ask;
        let request = ApprovalRequest {
            id: approval_id,
            history: None,
            session_id: state.session.id.clone(),
            tool_name,
            summary,
            detail,
            awaiting_parent,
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
    engine::publish_session(engine, &session).await
}

async fn on_question(
    engine: &Engine,
    live: &LiveSession,
    question_id: String,
    prompt: String,
    options: Vec<QuestionOption>,
    items: Vec<QuestionItem>,
    deferred: bool,
) -> Result<(), SessionError> {
    let has_team_router = engine.extra_mcps.read().await.is_some();
    let (session, request) = {
        let mut state = live.inner.lock().await;
        let awaiting_parent = has_team_router
            && state.session.parent_id.is_some()
            && state.session.permission == PermissionMode::Ask;
        let request = QuestionRequest {
            id: question_id,
            session_id: state.session.id.clone(),
            prompt,
            options,
            items,
            deferred,
            awaiting_parent,
            created_at: now_ms(),
        };
        state.pending_questions.push(request.clone());
        if !deferred {
            state.mark_wait_start();
            state.session.status = SessionStatus::WaitingApproval;
        }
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
    engine::publish_session(engine, &session).await
}

async fn on_turn_finished(
    engine: &Engine,
    live: &Arc<LiveSession>,
    ok: bool,
    interrupted: bool,
    error: Option<ErrorPayload>,
    mut usage: Option<TurnUsage>,
) -> Result<(), SessionError> {
    let error =
        (!ok && !interrupted).then(|| error.unwrap_or_else(|| ErrorCode::TurnFailed.into()));
    let connection_interrupted = error.as_ref().is_some_and(|err| {
        matches!(
            err.code,
            ErrorCode::AgentConnection | ErrorCode::AgentExited
        )
    });
    let (session_id, external_id) = {
        let state = live.inner.lock().await;
        (state.session.id.clone(), state.session.external_id.clone())
    };
    if let Some(usage) = usage.as_mut() {
        settle_cost(engine, &session_id, external_id.as_deref(), usage).await?;
    }
    let (finished, had_handoff, drain_system, should_drain_user, should_detach) = {
        let mut state = live.inner.lock().await;
        let had_handoff = state.in_flight_handoff.is_some();
        if connection_interrupted {
            state.preserve_turn_input();
        }
        let finished = state.finish_turn_state(ok, interrupted);
        let should_detach = state.session.archived;
        let drain_system = !should_detach && !state.system_queue.is_empty();
        let should_drain_user =
            !drain_system && !finished.hold_queue && !should_detach && !state.queue.is_empty();
        (
            finished,
            had_handoff,
            drain_system,
            should_drain_user,
            should_detach,
        )
    };
    let error = error.map(|mut err| {
        if had_handoff && crate::sessions::handoff::is_context_overflow_error(&err.detail) {
            err.detail = format!(
                "完整转接上下文超出目标模型上限，建议先切回原 Agent，在「会话信息」中压缩上下文后再切换（原始报错：{}）",
                err.detail
            );
        }
        err
    });
    engine::persist(engine, &finished.session).await?;
    engine::publish_session(engine, &finished.session).await?;
    engine::publish(
        engine,
        Some(&session_id),
        Event::TurnFinished {
            turn_id: finished.turn_id,
            ok,
            interrupted,
            error,
            duration_ms: finished.duration_ms,
            wait_ms: finished.wait_ms,
            model: Some(finished.model_label),
            provider: Some(finished.provider),
            external_id,
            usage,
        },
    )
    .await?;
    if finished.reset_failed_handoff_driver {
        relay(engine, live, context_boundary(ContextResetKind::Switch)).await?;
        live.force_stop_and_emit(engine).await;
        if connection_interrupted {
            // 原生线程已丢弃，续接时带上断流前收到的正文和工具结果。
            match crate::sessions::handoff::build_handoff_context(engine, &session_id, 0).await {
                Ok(Some(handoff)) => live.inner.lock().await.pending_handoff = Some(handoff),
                Ok(None) => {}
                Err(err) => tracing::warn!(%err, "更新失败轮的交接记录失败"),
            }
        }
    }
    if should_detach {
        live.detach_if_idle_locked(engine, None).await;
        return Ok(());
    }
    if drain_system {
        live.ensure_driver(engine).await?;
        let sys_text = live.inner.lock().await.system_queue.pop_front();
        if let Some(text) = sys_text {
            begin_system_turn(engine, live, &text).await?;
        }
        return Ok(());
    }
    if should_drain_user {
        // 先确保驱动就绪（尤其是失败交接停掉旧驱动后需重建），再出队避免拉起失败丢失排队消息。
        live.ensure_driver(engine).await?;
        let next = {
            let mut state = live.inner.lock().await;
            let item = state.queue.pop_front();
            let queue = queue_snapshot(&state.queue);
            item.map(|msg| (msg.text, msg.images, queue))
        };
        if let Some((text, images, queue)) = next {
            engine::publish(engine, Some(&session_id), Event::QueueUpdated { queue }).await?;
            begin_turn(engine, live, &text, images).await?;
        }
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
            state.preserve_turn_input();
            let finished = state.finish_turn_state(false, false);
            (finished.session.clone(), Some(finished))
        }
    };
    let (session, active_turn) = outcome;
    engine::persist(engine, &session).await?;
    engine::publish_session(engine, &session).await?;
    let Some(finished) = active_turn else {
        return Ok(());
    };
    let event = Event::TurnFinished {
        turn_id: finished.turn_id,
        ok: false,
        interrupted: false,
        error: Some(ErrorCode::AgentExited.into()),
        duration_ms: finished.duration_ms,
        wait_ms: finished.wait_ms,
        model: Some(finished.model_label),
        provider: Some(finished.provider),
        external_id: None,
        usage: None,
    };
    engine::publish(engine, Some(&session.id), event).await?;
    Ok(())
}
