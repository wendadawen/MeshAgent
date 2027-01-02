//! 驱动事件泵：消费底层 `DriverEvent`，按短窗口聚合流式增量并持久化广播。

mod batch;
mod decisions;
mod lifecycle;

use std::sync::Arc;

use mesh_protocol::{ContextResetKind, ErrorCode, ErrorPayload, Event};
use mesh_providers::DriverEvent;
use tokio::sync::{MutexGuard, mpsc};

use batch::{DELTA_FLUSH_BYTES, DeltaBatch, as_delta, wait_deadline};
pub(in crate::sessions) use decisions::{
    compute_pending_summary, compute_visible_pending_summary, is_stale_approval_error,
    sync_pending_summary,
};
use decisions::{on_approval, on_question};
use lifecycle::{apply_external_id, on_driver_closed, on_process_state, on_session_reset};
pub(in crate::sessions) use lifecycle::{commit_turn, on_turn_finished};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::LiveSession;
use crate::sessions::telemetry::on_context;
use crate::sessions::turn::settle_after_turn;

type PumpControl = (
    Option<tokio::sync::oneshot::Sender<()>>,
    tokio::sync::watch::Receiver<bool>,
);

/// 持续消费单个活跃驱动会话的事件流，直到驱动关闭。
pub(in crate::sessions) async fn run_pump(
    mut rx: mpsc::UnboundedReceiver<DriverEvent>,
    engine: Engine,
    live: Arc<LiveSession>,
    generation: u64,
    control: Option<PumpControl>,
) {
    let (mut startup_ready, mut drain) =
        control.unwrap_or_else(|| (None, live.draining.subscribe()));
    let mut batch = DeltaBatch::default();
    loop {
        if rx.is_empty()
            && let Some(tx) = startup_ready.take()
        {
            let _ = tx.send(());
        }
        tokio::select! {
            biased;
            _=async {let _=drain.wait_for(|v|*v).await;}, if !rx.is_closed()=>{rx.close();}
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
                        // 跨通道回滚前先刷出另一通道未落盘缓冲，保证事件流与实际渲染顺序一致。
                        if batch.kind.is_some_and(|cur| cur != channel)
                            && !flush_batch(&engine, &live, &mut batch, generation).await
                        {
                            return;
                        }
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
    if *drain.borrow() {
        return;
    }
    let _action = live.action.lock().await;
    if let Err(err) = on_driver_closed(&engine, &live, generation).await {
        abort_pump(&engine, &live, generation, err).await;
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
        state.hold_if_nonempty()
    };
    if broadcast_held {
        live.broadcast_queue_state(engine, "事件泵异常中止时").await;
    }
    let offline = live.detach_driver_async().await;
    // 若原收尾已取走回合，绝不能再次发送 TurnFinished。
    let result = if live.inner.lock().await.current_turn.is_some() {
        let error = match err {
            SessionError::Storage(detail) => {
                tracing::error!("会话存储失败导致本轮异常中止: {detail}");
                ErrorCode::Storage.into()
            }
            other => ErrorPayload::new(ErrorCode::TurnFailed, other.to_string()),
        };
        commit_turn(engine, live, false, false, Some(error), None)
            .await
            .map(|_| ())
    } else if let Some((rev, session)) = offline {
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
    let before_delivery = {
        let mut state = live.inner.lock().await;
        let generation = state.driver_gen;
        state.current_turn.as_mut().is_some_and(|turn| {
            let before = turn.self_segment == Some(generation);
            if before && matches!(event, DriverEvent::TurnFinished { .. }) {
                turn.self_segment = None;
            }
            before
        })
    };
    if before_delivery && matches!(event, DriverEvent::TurnFinished { .. }) {
        return Ok(());
    }
    if !before_delivery
        && matches!(
            &event,
            DriverEvent::QuestionRequested { .. }
                | DriverEvent::ApprovalRequested { .. }
                | DriverEvent::ToolStarted { .. }
                | DriverEvent::TurnFinished {
                    ok: true,
                    interrupted: false,
                    ..
                }
        )
    {
        crate::sessions::turn::confirm_delivery(engine, live, None).await;
    }
    // 审批和提问也算本轮已有进展，自动继续时不能重投原消息。
    if matches!(
        &event,
        DriverEvent::QuestionRequested { .. } | DriverEvent::ApprovalRequested { .. }
    ) && let Some(turn) = live.inner.lock().await.current_turn.as_mut()
    {
        turn.produced = true;
        turn.input = None;
    }
    match event {
        DriverEvent::InputAccepted { turn_id } => {
            crate::sessions::turn::confirm_delivery(engine, live, Some(&turn_id)).await;
            Ok(())
        }
        DriverEvent::SelfTurnStarted => crate::sessions::turn::adopt_self_turn(engine, live).await,
        DriverEvent::SelfTurnJoined => {
            if let Some(turn) = live.inner.lock().await.current_turn.as_mut() {
                turn.self_segment = None;
            }
            Ok(())
        }
        DriverEvent::SteerWaiting { id, waiting } => {
            if let Some(turn) = live.inner.lock().await.current_turn.as_mut() {
                turn.unseen_steers.retain(|x| *x != id);
                if waiting {
                    turn.unseen_steers.push(id);
                }
            }
            Ok(())
        }
        DriverEvent::ProcessStateChanged { alive } => on_process_state(engine, live, alive).await,
        DriverEvent::ExternalId { external_id } => {
            apply_external_id(engine, live, external_id).await
        }
        DriverEvent::SessionReset { reason } => on_session_reset(engine, live, reason).await,
        // 流式增量已在 `run_pump` 中经 `DeltaBatch` 拦截聚合，不会落入此处。
        DriverEvent::TextDelta { .. } | DriverEvent::ThinkingDelta { .. } => Ok(()),
        DriverEvent::StreamRollback { channel, chars } => {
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
    if matches!(
        event,
        Event::TextDelta { .. } | Event::ThinkingDelta { .. } | Event::ToolStarted { .. }
    ) && let Some(turn) = live.inner.lock().await.current_turn.as_mut()
    {
        turn.produced = true;
        turn.input = None;
    }
    engine::publish(engine, Some(&live.id), event).await?;
    Ok(())
}
