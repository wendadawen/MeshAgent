//! 轮次与上下文压缩启动、启动失败回滚与排队插话管理。

use std::sync::Arc;

use mesh_protocol::{Event, NoticeLevel, QueuedMessage, Session, SessionStatus};
use mesh_providers::{DriverSession, ProviderError};
use uuid::Uuid;

use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{LiveSession, is_busy, provider_err, queue_snapshot};
use crate::sessions::manager::SessionError;

/// 启动新一轮对话；若底层驱动拉起失败则立即回滚状态为 `Error`，防止会话卡死。
pub(super) async fn begin_turn(
    engine: &Engine,
    live: &LiveSession,
    text: &str,
) -> Result<(), SessionError> {
    let (driver, turn_id, session_id) = reserve_turn(engine, live, Some(text)).await?;
    let outcome = driver.send_turn(text).await;
    finish_launch(engine, live, &session_id, turn_id, outcome).await
}

/// 启动一轮上下文压缩，与普通轮次共享状态流转和失败回滚机制。
pub(super) async fn begin_compact(
    engine: &Engine,
    live: &LiveSession,
) -> Result<(), SessionError> {
    let (driver, turn_id, session_id) = reserve_turn(engine, live, None).await?;
    let outcome = driver.compact().await;
    finish_launch(engine, live, &session_id, turn_id, outcome).await
}

async fn reserve_turn(
    engine: &Engine,
    live: &LiveSession,
    user_text: Option<&str>,
) -> Result<(Arc<dyn DriverSession>, String, String), SessionError> {
    let (driver, turn_id, session) = {
        let mut state = live.inner.lock().await;
        if state.session.archived {
            return Err(SessionError::InvalidInput("会话已归档".into()));
        }
        if is_busy(state.session.status) {
            return Err(SessionError::InvalidInput("会话正忙".into()));
        }
        let driver = state
            .driver
            .clone()
            .ok_or_else(|| SessionError::Provider("会话驱动未就绪".into()))?;
        let turn_id = Uuid::new_v4().to_string();
        state.turn_id = Some(turn_id.clone());
        state.session.status = SessionStatus::Running;
        state.session.updated_at = now_ms();
        (driver, turn_id, state.session.clone())
    };

    let session_id = session.id.clone();
    engine::persist(engine, &session).await?;
    publish_session(engine, &session).await?;
    if let Some(text) = user_text {
        engine::publish(
            engine,
            Some(&session_id),
            Event::UserMessage {
                text: text.to_owned(),
            },
        )
        .await?;
    }
    engine::publish(
        engine,
        Some(&session_id),
        Event::TurnStarted {
            turn_id: turn_id.clone(),
        },
    )
    .await?;
    Ok((driver, turn_id, session_id))
}

async fn finish_launch(
    engine: &Engine,
    live: &LiveSession,
    session_id: &str,
    turn_id: String,
    outcome: Result<(), ProviderError>,
) -> Result<(), SessionError> {
    let Err(err) = outcome else {
        return Ok(());
    };
    let message = err.to_string();
    let failed = {
        let mut state = live.inner.lock().await;
        state.turn_id = None;
        state.session.status = SessionStatus::Error;
        state.session.updated_at = now_ms();
        state.session.clone()
    };
    let _ = engine::persist(engine, &failed).await;
    let _ = publish_session(engine, &failed).await;
    let _ = engine::publish(
        engine,
        Some(session_id),
        Event::TurnFinished {
            turn_id,
            ok: false,
            error: Some(message.clone()),
        },
    )
    .await;
    let _ = engine::publish(
        engine,
        Some(session_id),
        Event::Notice {
            title: "执行启动失败".into(),
            body: message,
            level: NoticeLevel::Error,
        },
    )
    .await;
    Err(provider_err(err))
}

/// 将忙时消息加入队列（`front = true` 用于中途插话，插到队首并清除暂停标记）。
pub(super) async fn enqueue(
    engine: &Engine,
    live: &LiveSession,
    text: String,
    front: bool,
) -> Result<String, SessionError> {
    let id = Uuid::new_v4().to_string();
    let (session_id, queue) = {
        let mut state = live.inner.lock().await;
        let message = QueuedMessage {
            id: id.clone(),
            text,
            queued_at: now_ms(),
        };
        if front {
            state.hold_queue = false;
            state.queue.push_front(message);
        } else {
            state.queue.push_back(message);
        }
        (state.session.id.clone(), queue_snapshot(&state.queue))
    };
    engine::publish(engine, Some(&session_id), Event::QueueUpdated { queue }).await?;
    Ok(id)
}

/// 发布最新的会话状态快照事件。
pub(super) async fn publish_session(
    engine: &Engine,
    session: &Session,
) -> Result<(), SessionError> {
    engine::publish(
        engine,
        Some(&session.id),
        Event::SessionUpdated {
            session: Box::new(session.clone()),
        },
    )
    .await?;
    Ok(())
}
