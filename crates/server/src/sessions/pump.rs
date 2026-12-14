//! 驱动事件泵：消费底层 `DriverEvent`，按短窗口聚合流式增量并持久化广播。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ContextResetKind, ErrorCode, ErrorPayload, Event, StreamChannel, TurnUsage};
use mesh_providers::DriverEvent;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::sessions::SessionError;
use crate::sessions::collab::{CollabFinish, publish_turn_finished};
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{LiveSession, is_busy, queue_snapshot};
use crate::sessions::pump_decisions::{on_approval, on_question};
use crate::sessions::telemetry::{context_boundary, on_context};
use crate::sessions::turn::{begin_system_turn, begin_turn, launch_promoted_message};

/// 流式文字/思考增量合并窗口（~22 Hz），在丝滑流式感与低 SQLite 写放大之间取得平衡。
const DELTA_FLUSH_WINDOW: Duration = Duration::from_millis(45);
/// 单批增量达到上限立即落盘，避免大块输出积压。
const DELTA_FLUSH_BYTES: usize = 2048;

#[derive(Default)]
struct DeltaBatch {
    kind: Option<StreamChannel>,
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
            StreamChannel::Text => Event::TextDelta { text },
            StreamChannel::Thinking => Event::ThinkingDelta { text },
        })
    }

    fn push(&mut self, kind: StreamChannel, text: &str) {
        if self.kind.is_none() {
            self.kind = Some(kind);
            self.deadline = Some(Instant::now() + DELTA_FLUSH_WINDOW);
        }
        self.buf.push_str(text);
    }

    /// 优先从尚未落盘的同通道内存缓冲末尾抵消回滚字数，返回仍需发事件撤回的剩余字数。
    fn rollback(&mut self, channel: StreamChannel, chars: usize) -> usize {
        if chars == 0 || self.kind != Some(channel) || self.buf.is_empty() {
            return chars;
        }
        let trimmed = trim_trailing_chars(&mut self.buf, chars);
        if self.buf.is_empty() {
            self.kind = None;
            self.deadline = None;
        }
        chars.saturating_sub(trimmed)
    }
}

fn trim_trailing_chars(buf: &mut String, count: usize) -> usize {
    let mut trimmed = 0;
    let mut cut = buf.len();
    for (idx, _) in buf.char_indices().rev() {
        if trimmed == count {
            break;
        }
        cut = idx;
        trimmed += 1;
    }
    buf.truncate(cut);
    trimmed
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
                if let DriverEvent::StreamRollback { channel, chars } = event {
                    let remaining = batch.rollback(channel, chars);
                    if remaining == 0 {
                        continue;
                    }
                    if !flush_batch(&engine, &live, &mut batch, generation).await {
                        return;
                    }
                    let _action = live.action.lock().await;
                    if live.inner.lock().await.driver_gen != generation {
                        return;
                    }
                    let rollback = DriverEvent::StreamRollback {
                        channel,
                        chars: remaining,
                    };
                    if let Err(err) = handle_event(&engine, &live, rollback).await {
                        tracing::warn!("处理驱动流回滚事件失败: {err}");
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

fn as_delta(event: &DriverEvent) -> Option<(StreamChannel, &str)> {
    match event {
        DriverEvent::TextDelta { text } => Some((StreamChannel::Text, text.as_str())),
        DriverEvent::ThinkingDelta { text } => Some((StreamChannel::Thinking, text.as_str())),
        _ => None,
    }
}

async fn wait_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// 在持有 `live.action` 并核对 `driver_gen == generation` 下刷出流式增量，杜绝旧进程残留增量污染切换后的新会话。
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
        DriverEvent::TextDelta { text } => relay(engine, live, Event::TextDelta { text }).await,
        DriverEvent::ThinkingDelta { text } => {
            relay(engine, live, Event::ThinkingDelta { text }).await
        }
        DriverEvent::StreamRollback { channel, chars } => {
            if chars == 0 {
                return Ok(());
            }
            relay(
                engine,
                live,
                Event::StreamRollback {
                    channel,
                    chars: chars as u64,
                },
            )
            .await
        }
        DriverEvent::ToolStarted {
            call_id,
            name,
            input_summary,
        } => {
            let ev = Event::ToolStarted {
                call_id,
                name,
                input_summary,
            };
            relay(engine, live, ev).await
        }
        DriverEvent::ToolFinished {
            call_id,
            ok,
            output_summary,
            input_summary,
        } => {
            let ev = Event::ToolFinished {
                call_id,
                ok,
                output_summary,
                input_summary,
            };
            relay(engine, live, ev).await
        }
        DriverEvent::ApprovalRequested {
            approval_id,
            tool_name,
            summary,
            detail,
        } => on_approval(engine, live, approval_id, tool_name, summary, detail).await,
        DriverEvent::QuestionRequested {
            question_id,
            items,
            deferred,
        } => on_question(engine, live, question_id, items, deferred).await,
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

/// 底层 CLI 续聊失败并重置原生线程时，清理失效线程标识并记录上下文切换边界。
async fn on_session_reset(
    engine: &Engine,
    live: &LiveSession,
    reason: String,
) -> Result<(), SessionError> {
    tracing::warn!(%reason, "底层原生会话已重置，已清理失效线程标识");
    let session = {
        let mut state = live.inner.lock().await;
        state.session.external_id = None;
        state.session.context_used = None;
        state.session.updated_at = now_ms();
        state.session.clone()
    };
    engine::persist(engine, &session).await?;
    relay(engine, live, context_boundary(ContextResetKind::Switch)).await?;
    engine::publish_session(engine, &session).await
}

async fn on_turn_finished(
    engine: &Engine,
    live: &Arc<LiveSession>,
    ok: bool,
    interrupted: bool,
    error: Option<ErrorPayload>,
    usage: Option<TurnUsage>,
) -> Result<(), SessionError> {
    let error =
        (!ok && !interrupted).then(|| error.unwrap_or_else(|| ErrorCode::TurnFailed.into()));
    let (collab_parent, finished, promoted, drain_user, drain_system, detach) = {
        let mut state = live.inner.lock().await;
        let collab_parent = state
            .dispatched
            .then(|| state.session.parent_id.clone())
            .flatten();
        let Some(finished) = state.finish_turn_state(ok, interrupted) else {
            return Ok(());
        };
        let detach = state.session.archived;
        let promoted = (!detach)
            .then(|| state.promoted_next.take())
            .flatten()
            .map(|msg| (msg, state.session.parent_id.is_none()));
        let hold_user = finished.hold_queue || interrupted;
        let drain_user = !detach && promoted.is_none() && !hold_user && !state.queue.is_empty();
        let drain_system =
            !detach && promoted.is_none() && !drain_user && !state.system_queue.is_empty();
        (
            collab_parent,
            finished,
            promoted,
            drain_user,
            drain_system,
            detach,
        )
    };
    let session_id = &finished.session.id;
    engine::persist_and_publish(engine, &finished.session).await?;
    publish_turn_finished(
        engine,
        &finished,
        ok,
        interrupted,
        error,
        usage,
        CollabFinish::async_turn(collab_parent.as_deref()),
    )
    .await?;
    if detach {
        live.detach_if_idle_locked(engine, None).await;
        return Ok(());
    }
    if let Some((msg, is_top_level)) = promoted {
        return launch_promoted_message(engine, live, msg, is_top_level).await;
    }
    if drain_user {
        // 用户排队优先于系统续跑：先确保驱动就绪，再出队避免拉起失败丢失排队消息。
        live.ensure_driver(engine).await?;
        let next = {
            let mut state = live.inner.lock().await;
            let item = state.queue.pop_front();
            let queue = queue_snapshot(&state.queue);
            item.map(|msg| (msg.text, msg.images, queue))
        };
        if let Some((text, images, queue)) = next {
            engine::publish(engine, Some(session_id), Event::QueueUpdated { queue }).await?;
            begin_turn(engine, live, &text, images).await?;
        }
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
    // 繁忙期间若发生 MCP 配置变更或总控撤权，回合结束转空闲后立即卸载已过期的常驻驱动。
    if live.inner.lock().await.mcp_dirty {
        live.detach_if_idle_locked(engine, None).await;
    }
    Ok(())
}

async fn on_driver_closed(
    engine: &Engine,
    live: &Arc<LiveSession>,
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
            let collab_parent = state
                .dispatched
                .then(|| state.session.parent_id.clone())
                .flatten();
            let finished = state.finish_turn_state(false, false);
            let promoted = (!state.session.archived)
                .then(|| state.promoted_next.take())
                .flatten()
                .map(|msg| (msg, state.session.parent_id.is_none()));
            (
                state.session.clone(),
                finished.map(|turn| (turn, collab_parent, promoted)),
            )
        }
    };
    let (session, active_turn) = outcome;
    let Some((finished, collab_parent, promoted)) = active_turn else {
        return engine::persist_and_publish(engine, &session).await;
    };
    engine::persist_and_publish(engine, &finished.session).await?;
    publish_turn_finished(
        engine,
        &finished,
        false,
        false,
        Some(ErrorCode::AgentExited.into()),
        None,
        CollabFinish::async_turn(collab_parent.as_deref()),
    )
    .await?;
    if let Some((msg, is_top_level)) = promoted {
        launch_promoted_message(engine, live, msg, is_top_level).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_batch_rollback_absorbs_buffered_chars_and_preserves_other_channel() {
        let mut batch = DeltaBatch::default();
        batch.push(StreamChannel::Text, "前置草稿⭐🚀");
        // 回滚 3 个字符（`稿⭐🚀`）完全在内存缓冲内吸收，无需下发事件。
        assert_eq!(batch.rollback(StreamChannel::Text, 3), 0);
        assert_eq!(batch.buf, "前置草");
        // 另一通道回滚不会误伤当前通道缓冲，原样透传剩余字数。
        assert_eq!(batch.rollback(StreamChannel::Thinking, 5), 5);
        assert_eq!(batch.buf, "前置草");
        // 回滚量大于当前缓冲时清空缓冲，仅返回需向已落盘历史回滚的差额。
        assert_eq!(batch.rollback(StreamChannel::Text, 10), 7);
        assert!(batch.is_empty());
        assert!(batch.kind.is_none());
        assert!(batch.deadline.is_none());
    }
}
