//! 轮次占位：在 `publish_lock` 内原子落盘 `Running` 快照与启动事件，仅在落盘成功后精准提交内存字段。

use std::sync::Arc;

use mesh_protocol::{
    CollabTurn, CollabTurnStatus, ErrorCode, ErrorPayload, Event, ImageAttachment, SessionStatus,
    TurnKind,
};
use mesh_providers::DriverSession;
use uuid::Uuid;

use super::{LaunchError, fail_committed_launch};
use crate::sessions::SessionError;
use crate::sessions::collab::{CollabDispatch, publish_collab_turn_locked};
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::{LiveSession, is_busy, spawn_stop_driver};
use crate::sessions::queue_state::QueueGate;
use crate::sessions::telemetry::ActiveTurn;
use crate::util::now_ms;

/// 占位并落盘一轮的参数（尚未向驱动投递）。
pub(super) struct ReserveSpec<'a> {
    pub(super) queued_id: Option<String>,
    pub(super) retry_of: Option<String>,
    pub(super) kind: TurnKind,
    /// 需落盘为 `UserMessage` 的文本与附件；`None` 表示不展示用户消息。
    pub(super) user_payload: Option<(&'a str, Vec<ImageAttachment>)>,
    pub(super) collab: Option<CollabDispatch>,
    pub(super) clear_auto_continue_paused: bool,
    /// 冷启动异步预热路径不要求驱动已就绪。
    pub(super) require_driver: bool,
    pub(super) background: bool,
    /// 本轮为回答某条指定 `deferred` 异步提问而启动（提交时绑定 `turn_id` 防重复提交）。
    pub(super) answering_question_id: Option<String>,
    /// 是否由用户主动发送消息触发（推进 `last_user_message_at` 并按需上浮已置顶会话）。
    pub(super) record_user_message_at: bool,
    pub(super) bumped_pinned_at: Option<i64>,
}

/// 占位成功后的结果：驱动句柄、轮次 ID、已落盘的协作轮次、用户消息序号与 `TurnStarted` 序号。
pub(super) struct Reserved {
    pub(super) driver: Option<Arc<dyn DriverSession>>,
    pub(super) turn_id: String,
    pub(super) collab: Option<CollabTurn>,
    pub(super) user_msg_seq: Option<u64>,
    pub(super) turn_started_seq: Option<u64>,
}

pub(super) async fn reserve_turn(
    engine: &Engine,
    live: &LiveSession,
    spec: ReserveSpec<'_>,
) -> Result<Reserved, LaunchError> {
    let ReserveSpec {
        retry_of,
        queued_id,
        kind,
        user_payload,
        collab,
        clear_auto_continue_paused,
        require_driver,
        background,
        answering_question_id,
        record_user_message_at,
        bumped_pinned_at,
    } = spec;
    let git_base_sha = if background || kind == TurnKind::Compact {
        None
    } else {
        let cwd = live.inner.lock().await.session.cwd.clone();
        match cwd.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(dir) => crate::workspace::git::turn_base_sha(std::path::Path::new(dir)).await,
            None => None,
        }
    };
    let mut gate = live.persist_gate.lock().await;
    let (
        driver,
        turn_id,
        active_turn,
        auto_title,
        open_gate,
        queue_after_open,
        updated_at,
        session,
    ) = {
        let state = live.inner.lock().await;
        if state.session.archived {
            return Err(SessionError::Archived.into());
        }
        if is_busy(state.session.status) {
            return Err(SessionError::Busy.into());
        }
        let driver = if require_driver {
            let Some(driver) = state.driver.clone() else {
                return Err(SessionError::Provider("会话驱动未就绪".into()).into());
            };
            Some(driver)
        } else {
            None
        };
        let has_stale_driver = !require_driver && state.driver.is_some();
        let auto_title = if kind == TurnKind::Chat
            && let Some((text, images)) = &user_payload
            && state.session.title.is_empty()
        {
            title_from_message(text, images)
        } else {
            None
        };
        let turn_id = collab
            .as_ref()
            .map(|c| c.turn_id)
            .unwrap_or_else(Uuid::new_v4)
            .to_string();
        let mut active_turn = ActiveTurn::new(
            turn_id.clone(),
            kind,
            &state.session,
            collab.is_some(),
            background,
        );
        active_turn.git_base_sha = git_base_sha;
        active_turn.answering_question_id = answering_question_id.clone();
        let open_gate = kind == TurnKind::Chat && collab.is_none();
        let cleared_queue_held =
            open_gate && state.gate == QueueGate::Held && !state.queue.is_empty();
        let queue_after_open = (cleared_queue_held || queued_id.is_some()).then(|| {
            let mut queue = crate::sessions::queue_state::queue_snapshot(&state.queue);
            queue.retain(|msg| Some(&msg.id) != queued_id.as_ref());
            queue
        });
        let updated_at = now_ms().max(state.session.updated_at);
        let mut session = state.session.clone();
        if let Some(title) = &auto_title {
            session.title = title.clone();
        }
        if has_stale_driver {
            session.process_alive = false;
        }
        if let Some(qid) = &answering_question_id {
            let mut occupied = state.in_flight_deferred_answers.clone();
            occupied.insert(qid.clone(), turn_id.clone());
            session.pending_summary = crate::sessions::pump::compute_visible_pending_summary(
                &state.pending,
                &state.pending_questions,
                &occupied,
            );
        }
        session.status = SessionStatus::Running;
        session.unread = false;
        session.updated_at = updated_at;
        if record_user_message_at {
            session.last_user_message_at = session.last_user_message_at.max(updated_at);
            if let Some(target_pin) = bumped_pinned_at
                && session.pinned_at.is_some()
            {
                session.pinned_at = Some(target_pin);
            }
        }
        (
            driver,
            turn_id,
            active_turn,
            auto_title,
            open_gate,
            queue_after_open,
            updated_at,
            session,
        )
    };

    let mut enriched = session.clone();
    engine.enrich_session(&mut enriched).await;
    let session_id = session.id.clone();
    let mut events = Vec::with_capacity(if user_payload.is_some() { 4 } else { 3 });
    events.push(Event::SessionUpdated {
        session: Box::new(enriched),
    });
    if let Some(qid) = &answering_question_id
        && queued_id.is_none()
    {
        events.push(Event::AnswerPending {
            question_id: qid.clone(),
            pending: true,
        });
    }
    if let Some(queue) = queue_after_open {
        events.push(Event::QueueUpdated { queue, held: false });
    }
    if let Some(turn_id) = retry_of {
        events.push(Event::TurnRetried { turn_id });
    }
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

    // 在单把 `publish_lock` 内以单事务原子落盘会话快照、按需解除暂停标记与启动事件，
    // 落盘成功后再精准提交本轮修改的字段，避免失败回滚或整结构覆盖踩掉并发 `mark_session_read`。
    let (saved_collab, user_msg_seq, started_seq) = {
        let guard = engine.publish_lock.lock().await;
        if engine.is_shutting_down() {
            return Err(SessionError::Busy.into());
        }
        let envelopes = engine
            .store
            .save_session_events_and_resume(&session, events, clear_auto_continue_paused)
            .await
            .map_err(engine::map_store)?;
        let stale_driver = {
            let mut state = live.inner.lock().await;
            // 冷启动事务提交时同步摘除旧脏驱动并递增 driver_gen，令旧事件泵立即失效，绝不误杀新冷启动轮次。
            let stale_driver = if !require_driver && state.driver.is_some() {
                state.take_driver().0
            } else {
                None
            };
            if let Some(title) = auto_title
                && state.session.title.is_empty()
            {
                state.session.title = title;
            }
            state.current_turn = Some(active_turn);
            if let Some(id) = queued_id {
                state.queue.retain(|m| m.id != id);
            }
            if let Some(qid) = answering_question_id {
                state
                    .in_flight_deferred_answers
                    .insert(qid, turn_id.clone());
            }
            if open_gate {
                state.gate = QueueGate::Open;
            }
            state.session.pending_summary = session.pending_summary.clone();
            state.session.status = SessionStatus::Running;
            state.session.unread = false;
            state.session.updated_at = updated_at;
            if record_user_message_at {
                state.session.last_user_message_at = session.last_user_message_at;
                if session.pinned_at.is_some() && state.session.pinned_at.is_some() {
                    state.session.pinned_at = session.pinned_at;
                }
            }
            *gate = state.advance_rev();
            stale_driver
        };
        drop(gate);
        if let Some(stale) = stale_driver {
            spawn_stop_driver(stale);
        }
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
            None => (None, user_msg_seq, started_seq),
            Some(Ok(saved)) => {
                if let Err(err) = publish_collab_turn_locked(engine, &guard, saved.clone()).await {
                    tracing::warn!(
                        parent_id = %saved.parent_id,
                        child_id = %saved.child_id,
                        turn_id = %saved.turn_id,
                        "广播协作开始事件失败: {err}"
                    );
                }
                (Some(saved), user_msg_seq, started_seq)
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
        turn_started_seq: started_seq,
    })
}

/// 未命名会话首条消息发出时自动取消息开头作为标题（最多 18 个字素簇，折叠空白/控制字符并避免腰斩国旗或 ZWJ 表情）。
fn title_from_message(text: &str, images: &[ImageAttachment]) -> Option<String> {
    const AUTO_TITLE_CLUSTERS: usize = 18;
    let collapse = |raw: &str| -> String {
        raw.split(|ch: char| ch.is_whitespace() || ch.is_control())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let collapsed = collapse(text);
    let source = if collapsed.is_empty() {
        images
            .iter()
            .map(|img| collapse(&img.name))
            .find(|name| !name.is_empty())
            .unwrap_or_else(|| {
                if images.is_empty() {
                    String::new()
                } else {
                    "图片".into()
                }
            })
    } else {
        collapsed
    };
    let title = take_grapheme_prefix(&source, AUTO_TITLE_CLUSTERS);
    (!title.is_empty()).then_some(title)
}

fn is_regional_indicator(ch: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&ch)
}

fn is_grapheme_extend(ch: char) -> bool {
    matches!(ch,
        '\u{0300}'..='\u{036F}'
        | '\u{1AB0}'..='\u{1AFF}'
        | '\u{1DC0}'..='\u{1DFF}'
        | '\u{20D0}'..='\u{20FF}'
        | '\u{FE00}'..='\u{FE0F}'
        | '\u{FE20}'..='\u{FE2F}'
        | '\u{1F3FB}'..='\u{1F3FF}'
        | '\u{E0100}'..='\u{E01EF}'
    )
}

/// 按最小扩展字素簇规则截取前缀（保持国旗区域指示符对、变体选择符、肤色修饰符与 ZWJ 序列完整）。
fn take_grapheme_prefix(source: &str, max_clusters: usize) -> String {
    let mut chars = source.chars().peekable();
    let mut out = String::new();
    let mut clusters = 0usize;
    while let Some(ch) = chars.next() {
        if clusters >= max_clusters {
            break;
        }
        out.push(ch);
        if is_regional_indicator(ch)
            && chars.peek().copied().is_some_and(is_regional_indicator)
            && let Some(pair) = chars.next()
        {
            out.push(pair);
        }
        loop {
            match chars.peek().copied() {
                Some(next) if is_grapheme_extend(next) => {
                    if let Some(ext) = chars.next() {
                        out.push(ext);
                    }
                }
                Some('\u{200D}') => {
                    if let Some(zwj) = chars.next() {
                        out.push(zwj);
                    }
                    if let Some(joined) = chars.next() {
                        out.push(joined);
                    }
                }
                _ => break,
            }
        }
        clusters += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(name: &str) -> ImageAttachment {
        ImageAttachment {
            name: name.into(),
            mime_type: "image/png".into(),
            data_base64: "YQ==".into(),
        }
    }

    #[test]
    fn title_from_message_collapses_control_chars_and_falls_back_for_blank_images() {
        assert_eq!(
            title_from_message("   ", &[img(" \n\t "), img("截图\n1.png\t")]),
            Some("截图 1.png".into())
        );
        assert_eq!(
            title_from_message("", &[img(" \r\n ")]),
            Some("图片".into())
        );
        assert_eq!(
            title_from_message("你好\n\t世界", &[]),
            Some("你好 世界".into())
        );
    }

    #[test]
    fn title_from_message_preserves_flag_emoji_grapheme_at_boundary() {
        let text = format!("{}🇨🇳后面", "a".repeat(17));
        let title = title_from_message(&text, &[]).expect("标题不应为空");
        assert_eq!(title, format!("{}🇨🇳", "a".repeat(17)));
        assert!(!title.ends_with('\u{1F1E8}'));
    }
}
