//! 轮次占位：在 `publish_lock` 内原子落盘 `Running` 快照与启动事件，失败时回滚内存态。

use std::sync::Arc;
use std::time::Instant;

use mesh_protocol::{
    CollabTurn, CollabTurnStatus, ErrorCode, ErrorPayload, Event, ImageAttachment, Session,
    SessionStatus, TurnKind,
};
use mesh_providers::DriverSession;
use uuid::Uuid;

use super::{LaunchError, fail_committed_launch};
use crate::sessions::SessionError;
use crate::sessions::collab::{CollabDispatch, publish_collab_turn_locked};
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{LiveSession, is_busy};
use crate::sessions::records::title_from_message;
use crate::sessions::telemetry::ActiveTurn;

async fn rollback_reserved_turn(live: &LiveSession, prev_session: &Session, prev_hold_queue: bool) {
    let mut state = live.inner.lock().await;
    state.session = prev_session.clone();
    state.advance_rev();
    state.current_turn = None;
    state.hold_queue = prev_hold_queue;
}

/// 占位并落盘一轮的参数（尚未向驱动投递）。
pub(super) struct ReserveSpec<'a> {
    pub(super) kind: TurnKind,
    /// 需落盘为 `UserMessage` 的文本与附件；`None` 表示不展示用户消息。
    pub(super) user_payload: Option<(&'a str, Vec<ImageAttachment>)>,
    pub(super) collab: Option<CollabDispatch>,
    pub(super) clear_auto_continue_paused: bool,
    /// 冷启动异步预热路径不要求驱动已就绪。
    pub(super) require_driver: bool,
}

/// 占位成功后的结果：驱动句柄、轮次 ID、已落盘的协作轮次、用户消息序号与落盘耗时。
pub(super) struct Reserved {
    pub(super) driver: Option<Arc<dyn DriverSession>>,
    pub(super) turn_id: String,
    pub(super) collab: Option<CollabTurn>,
    pub(super) user_msg_seq: Option<u64>,
    pub(super) db_ms: u64,
}

pub(super) async fn reserve_turn(
    engine: &Engine,
    live: &LiveSession,
    spec: ReserveSpec<'_>,
) -> Result<Reserved, LaunchError> {
    let ReserveSpec {
        kind,
        user_payload,
        collab,
        clear_auto_continue_paused,
        require_driver,
    } = spec;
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
    Ok(Reserved {
        driver,
        turn_id,
        collab: saved_collab,
        user_msg_seq,
        db_ms,
    })
}
