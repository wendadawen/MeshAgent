//! 驱动事件泵：消费底层 `DriverEvent`，按短窗口聚合流式增量并持久化广播。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ContextResetKind, ErrorCode, ErrorPayload, Event, SessionStatus, StreamChannel, TurnUsage,
};
use mesh_providers::DriverEvent;
use tokio::sync::{MutexGuard, mpsc};
use tokio::time::Instant;

use crate::sessions::SessionError;
use crate::sessions::collab::CollabFinish;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{LiveSession, is_busy};
use crate::sessions::pump_decisions::{on_approval, on_question};
use crate::sessions::queue_state::QueueGate;
use crate::sessions::telemetry::{context_boundary, on_context};
use crate::sessions::turn::{TurnOutcome, settle_after_turn, settle_turn};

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
    mut startup_ready: Option<tokio::sync::oneshot::Sender<()>>,
) {
    let mut batch = DeltaBatch::default();
    loop {
        if rx.is_empty()
            && let Some(tx) = startup_ready.take()
        {
            let _ = tx.send(());
        }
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
                // 回滚先被未落盘缓冲吸收，仅剩余字数才需要作为事件下发。
                let event = match event {
                    DriverEvent::StreamRollback { channel, chars } => {
                        let remaining = batch.rollback(channel, chars);
                        if remaining == 0 {
                            continue;
                        }
                        DriverEvent::StreamRollback {
                            channel,
                            chars: remaining,
                        }
                    }
                    other => other,
                };
                let Some(_action) = with_gen(&engine, &live, &mut batch, generation).await else {
                    return;
                };
                if let Err(err) = handle_event(&engine, &live, event).await {
                    abort_pump(&engine, &live, generation, err).await;
                    return;
                }
            }
        }
    }
    let _action = live.action.lock().await;
    if let Err(err) = on_driver_closed(&engine, &live, generation).await {
        abort_pump(&engine, &live, generation, err).await;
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

/// 取得 `live.action` 并核对 `driver_gen == generation`；旧驱动（已被替换）返回 `None`，泵应立即退出。
async fn enter_gen(live: &LiveSession, generation: u64) -> Option<MutexGuard<'_, ()>> {
    let action = live.action.lock().await;
    (live.inner.lock().await.driver_gen == generation).then_some(action)
}

/// 一次性取得 `live.action` 并核对代次后刷出缓冲增量，消除 flush 与事件处理之间的锁空窗。
async fn with_gen<'a>(
    engine: &Engine,
    live: &'a LiveSession,
    batch: &mut DeltaBatch,
    generation: u64,
) -> Option<MutexGuard<'a, ()>> {
    let action = enter_gen(live, generation).await?;
    if let Some(event) = batch.take_event()
        && let Err(err) = relay(engine, live, event).await
    {
        abort_pump(engine, live, generation, err).await;
        return None;
    }
    Some(action)
}

/// 在持有 `live.action` 并核对 `driver_gen == generation` 下刷出流式增量，杜绝旧进程残留增量污染切换后的新会话。
async fn flush_batch(
    engine: &Engine,
    live: &LiveSession,
    batch: &mut DeltaBatch,
    generation: u64,
) -> bool {
    let Some(event) = batch.take_event() else {
        return true;
    };
    let Some(_action) = enter_gen(live, generation).await else {
        return false;
    };
    if let Err(err) = relay(engine, live, event).await {
        abort_pump(engine, live, generation, err).await;
        return false;
    }
    true
}

/// 已持有 action。关键事件不能可靠发布时终止本代驱动，不重放可能已提交的事件，也不续跑队列。
async fn abort_pump(engine: &Engine, live: &LiveSession, generation: u64, err: SessionError) {
    tracing::warn!("驱动事件处理失败，停止本代事件泵: {err}");
    let broadcast_held = {
        let mut state = live.inner.lock().await;
        if state.driver_gen != generation {
            return;
        }
        let changed = state.gate != QueueGate::Held
            && (!state.queue.is_empty() || !state.system_queue.is_empty());
        if changed {
            state.gate = QueueGate::Held;
        }
        changed && !state.queue.is_empty()
    };
    if broadcast_held && let Err(err) = live.edit_queue(engine, |_| Ok(())).await {
        tracing::warn!("事件泵异常中止时广播队列暂停态失败: {err}");
    }
    let offline = live.detach_driver_async().await;
    // 若原收尾已取走回合，绝不能再次发送 TurnFinished。
    let result = if live.inner.lock().await.current_turn.is_some() {
        let error = match err {
            SessionError::Storage(detail) => ErrorPayload::new(ErrorCode::Storage, detail),
            other => ErrorPayload::new(ErrorCode::TurnFailed, other.to_string()),
        };
        commit_turn(engine, live, false, false, Some(error), None)
            .await
            .map(|_| ())
    } else if let Some((mut rev, mut session)) = offline {
        // 空闲态存在未消化系统唤醒时切为 Error，避免会话永久停留 Idle 且无法被空闲回收。
        {
            let mut state = live.inner.lock().await;
            if !state.system_queue.is_empty() && state.session.status != SessionStatus::Error {
                state.session.status = SessionStatus::Error;
                let (next_rev, next_session) = state.snapshot();
                rev = next_rev;
                session = next_session;
            }
        };
        live.persist_snapshot(engine, rev, &session, None).await
    } else {
        return;
    };
    if let Err(save_err) = result {
        tracing::warn!("事件泵异常收尾失败: {save_err}");
    }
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
        } => {
            if commit_turn(engine, live, ok, interrupted, error, usage).await?
                && let Err(err) = settle_after_turn(engine, live).await
            {
                // 上轮已提交成功，后续启动失败由队列层原样搁置，不得误退役仍可用的驱动。
                tracing::warn!("下一轮启动失败，队列已搁置: {err}");
            }
            Ok(())
        }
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
    let (rev, session) = {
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
        state.snapshot()
    };
    live.persist_snapshot(engine, rev, &session, None).await
}

async fn apply_external_id(
    engine: &Engine,
    live: &LiveSession,
    external_id: String,
) -> Result<(), SessionError> {
    let ((rev, session), replaced) = {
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
        (state.snapshot(), replaced)
    };
    let event = replaced.then(|| context_boundary(ContextResetKind::Switch));
    live.persist_snapshot(engine, rev, &session, event).await
}

/// 底层 CLI 续聊失败并重置原生线程时，清理失效线程标识、同步清零对应厂商档案游标并记录上下文切换边界。
async fn on_session_reset(
    engine: &Engine,
    live: &LiveSession,
    reason: String,
) -> Result<(), SessionError> {
    tracing::warn!(%reason, "底层原生会话已重置，已清理失效线程标识");
    let (rev, session) = {
        let mut state = live.inner.lock().await;
        state.session.external_id = None;
        state.session.context_used = None;
        state.session.updated_at = now_ms();
        state.snapshot()
    };
    let mut profiles = engine
        .store
        .get_agent_profiles(&session.id)
        .await
        .map_err(engine::map_store)?;
    if let Some(profile) = profiles
        .iter_mut()
        .find(|p| p.provider == session.provider && (p.external_id.is_some() || p.last_seq != 0))
    {
        profile.external_id = None;
        profile.last_seq = 0;
        engine
            .store
            .save_agent_profiles(&session.id, &profiles)
            .await
            .map_err(engine::map_store)?;
    }
    live.persist_snapshot(
        engine,
        rev,
        &session,
        Some(context_boundary(ContextResetKind::Switch)),
    )
    .await
}

pub(super) async fn on_turn_finished(
    engine: &Engine,
    live: &Arc<LiveSession>,
    ok: bool,
    interrupted: bool,
    error: Option<ErrorPayload>,
    usage: Option<TurnUsage>,
) -> Result<(), SessionError> {
    if commit_turn(engine, live, ok, interrupted, error, usage).await?
        && let Err(err) = settle_after_turn(engine, live).await
    {
        // 本轮已提交成功，后续队列收尾失败仅记日志，不得覆盖强停或回合终态提交结果。
        tracing::warn!("回合收尾后处理队列失败: {err}");
    }
    Ok(())
}

async fn commit_turn(
    engine: &Engine,
    live: &LiveSession,
    ok: bool,
    interrupted: bool,
    error: Option<ErrorPayload>,
    usage: Option<TurnUsage>,
) -> Result<bool, SessionError> {
    let error =
        (!ok && !interrupted).then(|| error.unwrap_or_else(|| ErrorCode::TurnFailed.into()));
    let (collab_parent, finished, broadcast_held) = {
        let mut state = live.inner.lock().await;
        let resumed_during_interrupt = state
            .current_turn
            .as_ref()
            .is_some_and(|turn| turn.queue_resumed_during_interrupt);
        // 打断收尾时兜底置位暂停闸门，防止打断期间新进的系统唤醒在同次收尾立刻续跑；
        // 若用户在打断收尾期间已显式入队或恢复队列（或处于 Promoting），不再翻回 Held。
        let held_now = interrupted
            && state.gate == QueueGate::Open
            && !resumed_during_interrupt
            && (!state.queue.is_empty() || !state.system_queue.is_empty());
        if held_now {
            state.gate = QueueGate::Held;
        }
        let collab_parent = state
            .dispatched()
            .then(|| state.session.parent_id.clone())
            .flatten();
        let Some(finished) = state.finish_turn_state(ok, interrupted) else {
            return Ok(false);
        };
        (collab_parent, finished, held_now && !state.queue.is_empty())
    };
    if broadcast_held && let Err(err) = live.edit_queue(engine, |_| Ok(())).await {
        tracing::warn!("回合收尾时广播队列暂停态失败: {err}");
    }
    let outcome = TurnOutcome {
        ok,
        interrupted,
        error,
        usage,
        git_base_sha: None,
        git_head_sha: None,
    };
    let collab = CollabFinish::async_turn(collab_parent.as_deref());
    settle_turn(engine, live, &finished, outcome, collab).await?;
    Ok(true)
}

async fn on_driver_closed(
    engine: &Engine,
    live: &Arc<LiveSession>,
    generation: u64,
) -> Result<(), SessionError> {
    let idle = {
        let mut state = live.inner.lock().await;
        if state.driver_gen != generation {
            return Ok(());
        }
        state.driver = None;
        state.driver_started_at = None;
        state.applied_auto_compact = None;
        state.mcp_dirty = false;
        let was_alive = state.session.process_alive;
        state.session.process_alive = false;
        if is_busy(state.session.status) {
            // 底层进程异常退出（AgentExited）后若仅余系统唤醒队列，搁置闸门避免同次收尾继续自动拉起新轮次。
            if state.queue.is_empty() && !state.system_queue.is_empty() {
                state.gate = QueueGate::Held;
            }
            None
        } else if was_alive {
            state.session.updated_at = now_ms();
            Some(state.snapshot())
        } else {
            return Ok(());
        }
    };
    if let Some((rev, session)) = idle {
        return live.persist_snapshot(engine, rev, &session, None).await;
    }
    on_turn_finished(
        engine,
        live,
        false,
        false,
        Some(ErrorCode::AgentExited.into()),
        None,
    )
    .await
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
        assert!(batch.buf.is_empty());
        assert!(batch.kind.is_none());
        assert!(batch.deadline.is_none());
    }
}
