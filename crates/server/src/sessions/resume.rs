//! 上游临时故障后的自动继续：回合不结束，到点后在原回合里再投递一次。
//! 定时与落盘复用后台定时器；用户操作经 `end_wait` 结束等待。

use std::sync::{Arc, Weak};
use std::time::Duration;

use mesh_protocol::{
    ApprovalDecision, DecisionActor, ErrorPayload, Event, SessionStatus, TurnKind,
};
use mesh_providers::TurnInput;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::{LiveSession, LiveState};
use crate::sessions::manager::SessionManager;
use crate::sessions::queue_state::QueueGate;
use crate::sessions::telemetry::ActiveTurn;
use crate::sessions::turn::{redeliver, settle_after_turn};
use crate::workspace::{BackgroundTaskManager, ResumeTicket};

/// 连续失败后的等待时间；用完仍失败才按失败收尾。
const DELAYS_SECS: [u64; 5] = [10, 30, 60, 180, 300];

/// 本轮已有输出时发给原生会话的续跑提示。
pub(super) const CONTINUE_PROMPT: &str =
    "上一次回复因上游临时故障中断。请接着原来的工作继续：先核对已经执行过的操作，不要重复执行。";

impl LiveState {
    pub(in crate::sessions) fn waiting_resume(&self) -> bool {
        self.current_turn.as_ref().is_some_and(|t| t.waiting)
    }

    fn resume_delay(&self, error: &ErrorPayload) -> Option<Duration> {
        let turn = self.current_turn.as_ref()?;
        if !matches!(turn.kind, TurnKind::Chat | TurnKind::System)
            || turn.interrupting
            || self.gate == QueueGate::Promoting
        {
            return None;
        }
        let transient = mesh_providers::transient_failure(error)?;
        let delay = DELAYS_SECS.get(self.consecutive_failures as usize)?;
        Some(transient.wait.unwrap_or(Duration::from_secs(*delay)))
    }
}

impl Engine {
    pub(super) fn background(&self) -> Option<Arc<BackgroundTaskManager>> {
        self.background.get().and_then(Weak::upgrade)
    }
}

/// 失败回合转入等待（调用方持有 `action`）。返回 `false` 表示应照常按失败收尾。
pub(super) async fn try_wait(
    engine: &Engine,
    live: &LiveSession,
    error: &ErrorPayload,
) -> Result<bool, SessionError> {
    let Some(background) = engine.background() else {
        return Ok(false);
    };
    let (delay, ticket) = {
        let state = live.inner.lock().await;
        let (Some(delay), Some(turn)) = (state.resume_delay(error), state.current_turn.as_ref())
        else {
            return Ok(false);
        };
        let ticket = ResumeTicket {
            turn_id: turn.id.clone(),
            attempt: state.consecutive_failures + 1,
            kind: turn.kind,
            dispatched: turn.dispatched,
            produced: turn.produced,
            receipts: turn.receipts.clone(),
            user_msg_seq: turn.user_msg_seq,
            hidden_input: turn
                .input
                .as_ref()
                .filter(|_| turn.user_msg_seq.is_none())
                .map(|input| input.text.clone()),
            git_base_sha: turn.git_base_sha.clone(),
            answer: turn
                .answering_question_id
                .clone()
                .zip(turn.answer.clone())
                .map(|(qid, (text, actor))| (qid, text, actor)),
            held: state.gate == QueueGate::Held,
        };
        (delay, ticket)
    };
    let (turn_id, attempt) = (ticket.turn_id.clone(), ticket.attempt);
    let resume_at = match background.schedule_resume(&live.id, delay, ticket).await {
        Ok(at) => at,
        Err(err) => {
            tracing::warn!(session_id = %live.id, %err, "登记自动继续失败，按失败收尾");
            return Ok(false);
        }
    };
    let (rev, session, unresolved) = {
        let mut state = live.inner.lock().await;
        state.consecutive_failures = attempt;
        // 本次投递已结束，它的审批和阻塞提问随之失效。
        let mut unresolved: Vec<Event> = state
            .pending
            .iter()
            .map(|ap| Event::ApprovalResolved {
                approval_id: ap.id.clone(),
                decision: ApprovalDecision::Deny,
            })
            .collect();
        unresolved.extend(
            state
                .pending_questions
                .iter()
                .filter(|q| !q.deferred)
                .map(|q| Event::QuestionResolved {
                    question_id: q.id.clone(),
                    answer: String::new(),
                    resolved_by: DecisionActor::Human,
                }),
        );
        state.pending.clear();
        state.pending_questions.retain(|q| q.deferred);
        if let Some(turn) = state.current_turn.as_mut() {
            turn.waiting = true;
        }
        crate::sessions::pump::sync_pending_summary(&mut state);
        state.session.status = SessionStatus::Running;
        let (rev, session) = state.snapshot();
        (rev, session, unresolved)
    };
    for event in unresolved {
        engine::publish(engine, Some(&live.id), event).await?;
    }
    let event = Event::AutoContinue {
        turn_id,
        resume_at: Some(resume_at),
    };
    live.persist_snapshot(engine, rev, &session, Some(event))
        .await?;
    Ok(true)
}

/// 立即继续等待中的回合（调用方持有 `action`）。轮次对不上说明等待已结束，直接忽略。
pub(super) async fn resume_locked(
    engine: &Engine,
    live: &Arc<LiveSession>,
    turn_id: &str,
) -> Result<(), SessionError> {
    if *live.draining.borrow() {
        return Err(SessionError::Busy);
    }
    let (session_id, parent_id, kind, input, user_msg_seq, produced) = {
        let state = live.inner.lock().await;
        let Some(turn) = state
            .current_turn
            .as_ref()
            .filter(|t| t.waiting && t.id == turn_id)
        else {
            return Ok(());
        };
        (
            state.session.id.clone(),
            turn.dispatched
                .then(|| state.session.parent_id.clone())
                .flatten(),
            turn.kind,
            turn.input.clone(),
            turn.user_msg_seq,
            turn.produced,
        )
    };
    // 没有任何输出时重新处理原消息。重启后原消息从事件里取回，交接上下文随投递重新拼接。
    let (input, compose_seq) = match (produced, input, user_msg_seq) {
        (false, Some(input), _) => (input, None),
        (false, None, Some(seq)) => {
            let original = engine
                .store
                .list_session_events_range_by_types(
                    &session_id,
                    Some(seq),
                    Some(seq),
                    &["user_message"],
                    1,
                )
                .await
                .map_err(engine::map_store)?
                .into_iter()
                .find_map(|env| match env.event {
                    Event::UserMessage { text, images, .. } => Some(TurnInput {
                        delivery_id: None,
                        text,
                        images,
                    }),
                    _ => None,
                });
            match original {
                Some(input) => (input, Some(seq)),
                None => (TurnInput::text(CONTINUE_PROMPT), None),
            }
        }
        _ => (TurnInput::text(CONTINUE_PROMPT), None),
    };
    let collab = match &parent_id {
        Some(pid) => engine
            .store
            .get_collab_turn(pid, &session_id, Some(turn_id))
            .await
            .map_err(engine::map_store)?,
        None => None,
    };
    if let Some(turn) = live.inner.lock().await.current_turn.as_mut() {
        turn.waiting = false;
        turn.initializing = Some(tokio::sync::watch::Sender::new(()));
    }
    // 先删定时记录再投递：重启最多让本轮中断，不会执行两次。
    if let Some(background) = engine.background() {
        background.remove_resume(&session_id, turn_id).await;
    }
    let event = Event::AutoContinue {
        turn_id: turn_id.to_owned(),
        resume_at: None,
    };
    // 轮次已转回投递中，广播失败也必须继续投递。
    if let Err(err) = engine::publish(engine, Some(&session_id), event).await {
        tracing::warn!(%session_id, "广播自动继续状态失败: {err}");
    }
    redeliver(
        engine,
        live,
        kind,
        turn_id.to_owned(),
        input,
        compose_seq,
        collab,
    );
    Ok(())
}

/// 用户操作结束等待（调用方持有 `action`）：本轮按已停止收尾，排队不搁置、也不在此出队。
pub(super) async fn end_wait(engine: &Engine, live: &LiveSession) -> Result<bool, SessionError> {
    {
        let mut state = live.inner.lock().await;
        let Some(turn) = state.current_turn.as_mut().filter(|t| t.waiting) else {
            return Ok(false);
        };
        turn.queue_resumed_during_interrupt = true;
    }
    crate::sessions::pump::commit_turn(engine, live, false, true, None, None).await?;
    Ok(true)
}

impl SessionManager {
    /// 定时器到点。
    pub(super) async fn fire_resume(
        &self,
        session_id: &str,
        ticket: &ResumeTicket,
    ) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        // 排队期间已经续跑过又失败时，旧定时器不得提前触发新的等待。
        if live.inner.lock().await.consecutive_failures != ticket.attempt {
            return Ok(());
        }
        resume_locked(&self.engine, &live, &ticket.turn_id).await
    }

    /// 切换配置前结束等待，排队消息在切换后按原顺序继续。
    pub(super) async fn settle_ended_wait(
        &self,
        live: &Arc<LiveSession>,
        ended: bool,
    ) -> Result<(), SessionError> {
        if ended {
            settle_after_turn(&self.engine, live).await?;
        }
        Ok(())
    }

    /// 启动恢复：复位遗留的忙碌会话，仍在等待自动继续的回合原样接回。
    pub(crate) async fn recover_busy_sessions(
        &self,
        now: i64,
    ) -> Result<Vec<String>, SessionError> {
        let tickets = match self.engine.background() {
            Some(background) => background.stored_resumes().await,
            None => Vec::new(),
        };
        let mut waiting = Vec::new();
        for (session_id, ticket) in tickets {
            let tail = self
                .engine
                .store
                .list_session_events_range_by_types_desc(
                    &session_id,
                    None,
                    None,
                    &["turn_started", "turn_finished"],
                    1,
                )
                .await
                .map_err(engine::map_store)?;
            if matches!(
                tail.first().map(|env| &env.event),
                Some(Event::TurnStarted { turn_id, .. }) if *turn_id == ticket.turn_id
            ) {
                waiting.push((session_id, ticket));
            }
        }
        let keep: Vec<_> = waiting
            .iter()
            .map(|(sid, ticket)| (sid.clone(), ticket.turn_id.clone()))
            .collect();
        let reset = self
            .engine
            .store
            .reset_busy_sessions(now, &keep)
            .await
            .map_err(engine::map_store)?;
        for (session_id, ticket) in waiting {
            let live = match self.live_for(&session_id).await {
                Ok(live) => live,
                Err(err) => {
                    tracing::warn!(%session_id, "接回等待自动继续的会话失败: {err}");
                    continue;
                }
            };
            let mut state = live.inner.lock().await;
            if state.session.archived || state.session.status != SessionStatus::Running {
                continue;
            }
            let mut turn = ActiveTurn::new(
                ticket.turn_id,
                ticket.kind,
                &state.session,
                ticket.dispatched,
                false,
            );
            turn.waiting = true;
            turn.produced = ticket.produced;
            turn.receipts = ticket.receipts;
            turn.user_msg_seq = ticket.user_msg_seq;
            turn.input = ticket.hidden_input.map(TurnInput::text);
            turn.git_base_sha = ticket.git_base_sha;
            if let Some((qid, text, actor)) = ticket.answer {
                state
                    .in_flight_deferred_answers
                    .insert(qid.clone(), turn.id.clone());
                turn.answering_question_id = Some(qid);
                turn.answer = Some((text, actor));
            }
            state.current_turn = Some(turn);
            state.consecutive_failures = ticket.attempt;
            state.gate = if ticket.held {
                QueueGate::Held
            } else {
                QueueGate::Open
            };
        }
        Ok(reset)
    }
}
