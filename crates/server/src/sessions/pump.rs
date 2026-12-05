//! 驱动事件泵：消费底层 `DriverEvent`，按短窗口聚合流式增量并持久化广播。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ApprovalRequest, Event, NoticeLevel, SessionStatus};
use mesh_providers::DriverEvent;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{LiveSession, is_busy, queue_snapshot};
use crate::sessions::manager::SessionError;
use crate::sessions::turn::{begin_turn, publish_session};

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
                    break;
                };
                match event {
                    DriverEvent::TextDelta { text } => {
                        if batch.kind == Some(DeltaKind::Thinking) {
                            flush_batch(&engine, &live, &mut batch).await;
                        }
                        batch.push(DeltaKind::Text, &text);
                        if batch.buf.len() >= DELTA_FLUSH_BYTES {
                            flush_batch(&engine, &live, &mut batch).await;
                        }
                    }
                    DriverEvent::ThinkingDelta { text } => {
                        if batch.kind == Some(DeltaKind::Text) {
                            flush_batch(&engine, &live, &mut batch).await;
                        }
                        batch.push(DeltaKind::Thinking, &text);
                        if batch.buf.len() >= DELTA_FLUSH_BYTES {
                            flush_batch(&engine, &live, &mut batch).await;
                        }
                    }
                    other => {
                        flush_batch(&engine, &live, &mut batch).await;
                        let _action = live.action.lock().await;
                        if let Err(err) = handle_event(&engine, &live, other).await {
                            tracing::warn!("驱动事件处理失败: {err}");
                        }
                    }
                }
            }
        }
    }
    flush_batch(&engine, &live, &mut batch).await;
    let _action = live.action.lock().await;
    if let Err(err) = on_driver_closed(&engine, &live, generation).await {
        tracing::warn!("驱动关闭后的状态回写失败: {err}");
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
        tracing::warn!("流式增量落盘失败: {err}");
    }
}

async fn handle_event(
    engine: &Engine,
    live: &LiveSession,
    event: DriverEvent,
) -> Result<(), SessionError> {
    match event {
        DriverEvent::ExternalId { external_id } => {
            apply_external_id(engine, live, external_id).await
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
        DriverEvent::ContextUpdated { used, limit } => on_context(engine, live, used, limit).await,
        DriverEvent::TurnFinished { ok, error } => on_turn_finished(engine, live, ok, error).await,
    }
}

async fn relay(engine: &Engine, live: &LiveSession, event: Event) -> Result<(), SessionError> {
    let session_id = live.inner.lock().await.session.id.clone();
    engine::publish(engine, Some(&session_id), event).await?;
    Ok(())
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
            tool_name: tool_name.clone(),
            summary: summary.clone(),
            detail,
            created_at: now_ms(),
        };
        state.pending.push(request.clone());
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
    engine::publish(
        engine,
        Some(&session_id),
        Event::Notice {
            title: "需要审批".into(),
            body: format!("工具 {tool_name} 等待确认：{summary}"),
            level: NoticeLevel::ActionRequired,
        },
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
        state.session.context_limit = limit;
        state.session.updated_at = now_ms();
        state.session.clone()
    };
    engine::persist(engine, &session).await?;
    engine::publish(
        engine,
        Some(&session.id),
        Event::ContextUpdated { used, limit },
    )
    .await?;
    publish_session(engine, &session).await
}

async fn on_turn_finished(
    engine: &Engine,
    live: &LiveSession,
    ok: bool,
    error: Option<String>,
) -> Result<(), SessionError> {
    let (session, turn_id, next, queue) = {
        let mut state = live.inner.lock().await;
        state.pending.clear();
        let turn_id = state.turn_id.take().unwrap_or_else(|| "turn".to_owned());
        let hold = state.hold_queue;
        state.hold_queue = false;
        state.session.status = if ok {
            SessionStatus::Idle
        } else {
            SessionStatus::Error
        };
        state.session.updated_at = now_ms();
        state.last_activity = std::time::Instant::now();
        let next = if hold {
            None
        } else {
            state.queue.pop_front().map(|item| item.text)
        };
        let queue = queue_snapshot(&state.queue);
        (state.session.clone(), turn_id, next, queue)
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
            error: error.clone(),
        },
    )
    .await?;
    let (title, body, level) = if ok {
        (
            "本轮完成",
            "助手已完成本轮回复".to_owned(),
            NoticeLevel::Info,
        )
    } else {
        (
            "本轮失败",
            error.unwrap_or_else(|| "执行失败".to_owned()),
            NoticeLevel::Error,
        )
    };
    engine::publish(
        engine,
        Some(&session_id),
        Event::Notice {
            title: title.to_owned(),
            body,
            level,
        },
    )
    .await?;
    if let Some(text) = next {
        engine::publish(engine, Some(&session_id), Event::QueueUpdated { queue }).await?;
        begin_turn(engine, live, &text).await?;
    }
    Ok(())
}

async fn on_driver_closed(
    engine: &Engine,
    live: &LiveSession,
    generation: u64,
) -> Result<(), SessionError> {
    let session = {
        let mut state = live.inner.lock().await;
        if state.driver_gen != generation {
            return Ok(());
        }
        state.driver = None;
        if !is_busy(state.session.status) {
            return Ok(());
        }
        state.pending.clear();
        state.turn_id = None;
        state.session.status = SessionStatus::Error;
        state.session.updated_at = now_ms();
        state.session.clone()
    };
    engine::persist(engine, &session).await?;
    publish_session(engine, &session).await?;
    engine::publish(
        engine,
        Some(&session.id),
        Event::Notice {
            title: "本轮失败".into(),
            body: "驱动事件流已结束".into(),
            level: NoticeLevel::Error,
        },
    )
    .await?;
    Ok(())
}
