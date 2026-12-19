//! 轮次占位：在 `publish_lock` 内原子落盘 `Running` 快照与启动事件，失败时回滚内存态。

use std::sync::Arc;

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
use crate::sessions::queue_state::QueueGate;
use crate::sessions::telemetry::ActiveTurn;

async fn rollback_reserved_turn(live: &LiveSession, prev_session: &Session, prev_gate: QueueGate) {
    let mut state = live.inner.lock().await;
    state.session = prev_session.clone();
    state.advance_rev();
    state.current_turn = None;
    state.gate = prev_gate;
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

/// 占位成功后的结果：驱动句柄、轮次 ID、已落盘的协作轮次与用户消息序号。
pub(super) struct Reserved {
    pub(super) driver: Option<Arc<dyn DriverSession>>,
    pub(super) turn_id: String,
    pub(super) collab: Option<CollabTurn>,
    pub(super) user_msg_seq: Option<u64>,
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
    let (driver, turn_id, (rev, session), prev_session, prev_gate) = {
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
        let prev_gate = state.gate;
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
            state.gate = QueueGate::Open;
        }
        state.session.status = SessionStatus::Running;
        state.session.unread = false;
        state.session.updated_at = now_ms();
        (driver, turn_id, state.snapshot(), prev_session, prev_gate)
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
                rollback_reserved_turn(live, &prev_session, prev_gate).await;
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
        let upserted = match collab {
            Some(dispatch) => {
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
                Some(
                    engine
                        .store
                        .upsert_collab_turn(&running)
                        .await
                        .map_err(engine::map_store),
                )
            }
            None => None,
        };
        // 启动事件已随事务落盘：无论协作记录写入成败都必须广播，客户端才不会错过本轮开始。
        for env in envelopes {
            let _ = engine.events.send(env);
        }
        match upserted {
            None => (None, user_msg_seq),
            Some(Ok(saved)) => {
                if let Err(err) = publish_collab_turn_locked(engine, &guard, saved.clone()).await {
                    tracing::warn!(
                        parent_id = %saved.parent_id,
                        child_id = %saved.child_id,
                        turn_id = %saved.turn_id,
                        "广播协作开始事件失败: {err}"
                    );
                }
                (Some(saved), user_msg_seq)
            }
            Some(Err(err)) => {
                drop(guard);
                let error = ErrorPayload::new(ErrorCode::TurnFailed, err.to_string());
                fail_committed_launch(engine, live, None, error, true).await;
                return Err(LaunchError::Committed(err));
            }
        }
    };
    Ok(Reserved {
        driver,
        turn_id,
        collab: saved_collab,
        user_msg_seq,
    })
}

/// 未命名会话首条消息发出时自动取消息开头作为标题（最多 18 字符）。
fn title_from_message(text: &str, images: &[ImageAttachment]) -> Option<String> {
    const AUTO_TITLE_CHARS: usize = 18;
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let source = if collapsed.is_empty() {
        images.first().map(|img| img.name.trim().to_owned())?
    } else {
        collapsed
    };
    let title: String = source.chars().take(AUTO_TITLE_CHARS).collect();
    (!title.is_empty()).then_some(title)
}
