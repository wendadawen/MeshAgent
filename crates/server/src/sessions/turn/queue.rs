//! 用户排队、插话和终态续跑；所有出队操作均在调用方持有 action 锁时执行。

use std::sync::Arc;

use mesh_protocol::{Event, ImageAttachment, QueuedMessage, SessionStatus, TurnKind};
use mesh_providers::{ProviderError, TurnInput};
use uuid::Uuid;

use super::{LaunchError, TurnSpec, after_launch, begin_turn_with_kind};
use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{LiveSession, provider_err, queue_snapshot};

/// 调用方持有本会话 action 锁，保证插话回执先于该轮结束事件落库。只在明确未投递时才排队。
pub(in crate::sessions) async fn try_steer(
    engine: &Engine,
    live: &LiveSession,
    text: &str,
    images: &[ImageAttachment],
) -> Result<bool, SessionError> {
    let (session_id, turn_id, driver) = {
        let state = live.inner.lock().await;
        if state.session.status != SessionStatus::Running
            || state.hold_queue
            || state.promoted_next.is_some()
            || state.cold_launching()
            || state.turn_kind() != Some(TurnKind::Chat)
        {
            return Ok(false);
        }
        let (Some(driver), Some(turn_id)) = (&state.driver, state.turn_id()) else {
            return Ok(false);
        };
        (
            state.session.id.clone(),
            turn_id.to_owned(),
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
pub(in crate::sessions) async fn enqueue(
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
        state.hold_queue = false;
        state.queue.push_back(message);
        (state.session.id.clone(), queue_snapshot(&state.queue))
    };
    engine::publish(engine, Some(&session_id), Event::QueueUpdated { queue }).await?;
    Ok(id)
}

async fn restore_promoted_front(engine: &Engine, live: &LiveSession, msg: QueuedMessage) {
    let (sid, queue) = {
        let mut state = live.inner.lock().await;
        state.queue.push_front(msg);
        (state.session.id.clone(), queue_snapshot(&state.queue))
    };
    if let Err(err) = engine::publish(engine, Some(&sid), Event::QueueUpdated { queue }).await {
        tracing::warn!(session_id = %sid, "广播队列更新失败: {err}");
    }
}

/// 空闲态提升和忙态收尾共用启动逻辑，只有尚未提交的消息可以再次入队。
pub(in crate::sessions) async fn launch_promoted_message(
    engine: &Engine,
    live: &Arc<LiveSession>,
    msg: QueuedMessage,
    is_top_level: bool,
) -> Result<(), SessionError> {
    let result = launch_queued(engine, live, msg, is_top_level, true).await;
    after_launch(engine, live, result).await
}

async fn launch_queued(
    engine: &Engine,
    live: &Arc<LiveSession>,
    msg: QueuedMessage,
    resume: bool,
    publish_queue: bool,
) -> Result<(), LaunchError> {
    let result = async {
        if publish_queue {
            let (sid, queue) = {
                let state = live.inner.lock().await;
                (state.session.id.clone(), queue_snapshot(&state.queue))
            };
            engine::publish(engine, Some(&sid), Event::QueueUpdated { queue }).await?;
        }
        live.ensure_driver(engine).await?;
        let spec = TurnSpec {
            kind: TurnKind::Chat,
            text: &msg.text,
            images: msg.images.clone(),
            collab: None,
            record_user_message: true,
            clear_auto_continue_paused: resume,
        };
        begin_turn_with_kind(engine, live, spec).await?;
        Ok(())
    }
    .await;
    if matches!(result, Err(LaunchError::BeforeCommit(_))) {
        restore_promoted_front(engine, live, msg).await;
    }
    result
}

/// 所有终态走同一条续跑路径。连续投递失败时迭代消费已记账的轮次，避免递归和重复发送。
pub(in crate::sessions) async fn settle_after_turn(
    engine: &Engine,
    live: &Arc<LiveSession>,
) -> Result<(), SessionError> {
    loop {
        let mut state = live.inner.lock().await;
        if state.session.archived {
            drop(state);
            live.detach_if_idle_locked(engine, None).await;
            return Ok(());
        }
        let result = if let Some(msg) = state.promoted_next.take() {
            let resume = state.session.parent_id.is_none();
            drop(state);
            launch_queued(engine, live, msg, resume, false).await
        } else if !state.hold_queue
            && let Some(msg) = state.queue.pop_front()
        {
            drop(state);
            launch_queued(engine, live, msg, false, true).await
        } else if let Some(text) = state.system_queue.pop_front() {
            drop(state);
            let result = async {
                live.ensure_driver(engine).await?;
                let spec = TurnSpec {
                    kind: TurnKind::System,
                    text: &text,
                    images: Vec::new(),
                    collab: None,
                    record_user_message: true,
                    clear_auto_continue_paused: false,
                };
                begin_turn_with_kind(engine, live, spec).await?;
                Ok(())
            }
            .await;
            if matches!(result, Err(LaunchError::BeforeCommit(_))) {
                live.inner.lock().await.system_queue.push_front(text);
            }
            result
        } else {
            let dirty = state.mcp_dirty;
            drop(state);
            if dirty {
                live.detach_if_idle_locked(engine, None).await;
            }
            return Ok(());
        };
        match result {
            Ok(()) => return Ok(()),
            Err(LaunchError::BeforeCommit(err)) => return Err(err),
            Err(LaunchError::Committed(err)) => {
                tracing::warn!("排队轮次投递失败，继续处理下一项：{err}")
            }
        }
    }
}
