//! 用户排队、插话和终态续跑；所有出队操作均在调用方持有 action 锁时执行。

use std::sync::Arc;

use mesh_protocol::{
    DecisionActor, ErrorCode, ErrorPayload, Event, ImageAttachment, QueuedMessage, SessionStatus,
    TurnKind,
};
use mesh_providers::{ProviderError, TurnInput};
use uuid::Uuid;

use super::{LaunchError, TurnSpec, after_launch, launch_auto};
use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::{LiveSession, is_busy, provider_err};
use crate::sessions::queue_state::{
    Next, QueueGate, check_agy_deferred_images, check_queue_enqueue_budget, queue_snapshot,
    queued_meta,
};
use crate::util::now_ms;

/// 轮内插话投递结果：显式区分「已投递但落库广播失败」与「确定未投递」，严禁二次入队双投递。
pub(in crate::sessions) enum SteerOutcome {
    Steered,
    NotSteered,
    SteeredPersistFailed(SessionError),
}

/// 调用方持有本会话 action 锁，保证插话回执先于该轮结束事件落库。只在明确未投递时才排队。
pub(in crate::sessions) async fn try_steer(
    engine: &Engine,
    live: &LiveSession,
    text: &str,
    images: &[ImageAttachment],
    resolve_deferred: bool,
) -> Result<SteerOutcome, SessionError> {
    // 忙态斜杠命令（如 /compact、/clear 或自定义命令）绝不走轮内插话，一律排入等待队列。
    if text.trim_start().starts_with('/') {
        return Ok(SteerOutcome::NotSteered);
    }
    let (session_id, turn_id, driver) = {
        let state = live.inner.lock().await;
        if state.session.status != SessionStatus::Running
            || state.gate != QueueGate::Open
            || state.cold_launching()
            || state.interrupting()
            || !matches!(state.turn_kind(), Some(TurnKind::Chat | TurnKind::System))
        {
            return Ok(SteerOutcome::NotSteered);
        }
        let (Some(driver), Some(turn_id)) = (&state.driver, state.turn_id()) else {
            return Ok(SteerOutcome::NotSteered);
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
            let steered_text = input.text.clone();
            if let Err(err) = engine::publish(
                engine,
                Some(&session_id),
                Event::UserSteered {
                    turn_id,
                    text: input.text,
                    images: input.images,
                },
            )
            .await
            {
                return Ok(SteerOutcome::SteeredPersistFailed(err));
            }
            // 仅普通用户插话闭合未被在途正式回答占用的异步提问；审批拒绝附言严禁误闭合无关提问。
            if resolve_deferred && !steered_text.trim().is_empty() {
                resolve_deferred_questions(engine, live, &steered_text, DecisionActor::Human, None)
                    .await;
            }
            Ok(SteerOutcome::Steered)
        }
        Err(ProviderError::Unsupported(_)) => Ok(SteerOutcome::NotSteered),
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
    enqueue_inner(engine, live, text, images, true, false).await
}

/// 忙态人工回答 `deferred` 提问并原子解除协作自动继续暂停标记（入队失败绝不误解除暂停）。
pub(in crate::sessions) async fn enqueue_with_resume(
    engine: &Engine,
    live: &LiveSession,
    text: String,
    images: Vec<ImageAttachment>,
    clear_auto_continue_paused: bool,
) -> Result<String, SessionError> {
    enqueue_inner(engine, live, text, images, true, clear_auto_continue_paused).await
}

/// 审批拒绝理由回退排队：保留当前 `QueueGate`（不擅自释放打断搁置的旧排队消息）。
pub(in crate::sessions) async fn enqueue_preserving_gate(
    engine: &Engine,
    live: &LiveSession,
    text: String,
    images: Vec<ImageAttachment>,
) -> Result<String, SessionError> {
    enqueue_inner(engine, live, text, images, false, false).await
}

async fn enqueue_inner(
    engine: &Engine,
    live: &LiveSession,
    text: String,
    images: Vec<ImageAttachment>,
    resume_gate: bool,
    clear_auto_continue_paused: bool,
) -> Result<String, SessionError> {
    let id = Uuid::new_v4().to_string();
    let image_bytes: usize = images.iter().map(|img| img.data_base64.len()).sum();
    let message = QueuedMessage {
        id: id.clone(),
        text,
        images,
        queued_at: now_ms(),
    };
    let preview = queued_meta(&message);
    live.commit_queue_edit_with_resume(
        engine,
        clear_auto_continue_paused,
        |state| {
            check_queue_enqueue_budget(&state.queue, preview.text.len(), image_bytes)?;
            let mut queue = queue_snapshot(&state.queue);
            queue.push(preview);
            let next_gate = if resume_gate && state.gate == QueueGate::Held {
                QueueGate::Open
            } else {
                state.gate
            };
            Ok((queue, next_gate == QueueGate::Held, ()))
        },
        |state, ()| {
            if resume_gate {
                state.open_gate_for_resume();
            }
            state.queue.push_back(message);
        },
    )
    .await?;
    Ok(id)
}

/// 空闲态提升：只有尚未提交的消息可以按原位置放回，严格保持 FIFO 顺序。
pub(in crate::sessions) async fn launch_promoted_message(
    engine: &Engine,
    live: &Arc<LiveSession>,
    msg: QueuedMessage,
    orig_pos: usize,
    resume: bool,
) -> Result<(), SessionError> {
    let msg_id = msg.id.clone();
    let answering_question_id = live
        .inner
        .lock()
        .await
        .in_flight_deferred_answers
        .iter()
        .find_map(|(qid, owner)| (owner == &msg_id).then(|| qid.clone()));
    let next = Next::User { msg, resume };
    let result = launch_next(engine, live, &next, answering_question_id.as_deref()).await;
    if matches!(result, Err(LaunchError::BeforeCommit(_))) {
        let Next::User { msg, .. } = next else {
            return after_launch(engine, live, result).await;
        };
        // 先在 `live.inner` 内完成恢复落态再广播，杜绝并发读者观察到队列撕裂态。
        let (session_id, queue, held) = {
            let mut state = live.inner.lock().await;
            let dest = orig_pos.min(state.queue.len());
            state.queue.insert(dest, msg);
            (
                state.session.id.clone(),
                queue_snapshot(&state.queue),
                state.is_queue_held(),
            )
        };
        if let Err(err) = engine::publish(
            engine,
            Some(&session_id),
            Event::QueueUpdated { queue, held },
        )
        .await
        {
            tracing::warn!("放回提升失败的排队消息时广播出错: {err}");
        }
    }
    after_launch(engine, live, result).await
}

/// 启动收尾后选出的下一项；用户消息出队后先广播最新队列。
async fn launch_next(
    engine: &Engine,
    live: &Arc<LiveSession>,
    next: &Next,
    answering_question_id: Option<&str>,
) -> Result<(), LaunchError> {
    let spec = match next {
        Next::User { msg, resume } => {
            {
                let state = live.inner.lock().await;
                check_agy_deferred_images(&state, &msg.images)?;
            }
            live.publish_queue_snapshot(engine).await?;
            let mut spec = TurnSpec::chat(&msg.text, msg.images.clone(), *resume);
            if let Some(qid) = answering_question_id {
                spec = spec.with_answering_question(qid);
            }
            spec
        }
        Next::System(text) => TurnSpec::system(text),
        Next::Idle => return Ok(()),
    };
    launch_auto(engine, live, spec).await?;
    Ok(())
}

/// 续跑在入库前失败：先在 `live.inner` 内原样放回队首并搁置闸门（防撕裂态与死循环重试），
/// 再广播 `QueueUpdated`、置 `Error`+`unread` 并补发 `TurnFinished(ok=false)`。
async fn park_failed_launch(engine: &Engine, live: &LiveSession, next: Next, err: &SessionError) {
    let (session_id, queue, held) = {
        let mut state = live.inner.lock().await;
        state.restore(next);
        if !state.queue.is_empty() || !state.system_queue.is_empty() {
            state.gate = QueueGate::Held;
        }
        (
            state.session.id.clone(),
            queue_snapshot(&state.queue),
            state.is_queue_held(),
        )
    };
    if let Err(pub_err) = engine::publish(
        engine,
        Some(&session_id),
        Event::QueueUpdated { queue, held },
    )
    .await
    {
        tracing::warn!("广播续跑失败后的队列状态出错: {pub_err}");
    }
    let (rev, session) = {
        let mut state = live.inner.lock().await;
        if state.session.archived || state.current_turn.is_some() || is_busy(state.session.status) {
            return;
        }
        state.session.status = SessionStatus::Error;
        state.session.unread = state.session.parent_id.is_none();
        state.session.updated_at = now_ms();
        state.snapshot()
    };
    let code = match err {
        SessionError::Provider(_) => ErrorCode::ProviderUnavailable,
        SessionError::Storage(_) => ErrorCode::Storage,
        SessionError::InvalidInput(_) => ErrorCode::InvalidInput,
        _ => ErrorCode::TurnFailed,
    };
    let finished_event = Event::TurnFinished {
        turn_id: Uuid::new_v4().to_string(),
        ok: false,
        interrupted: false,
        error: Some(ErrorPayload::new(code, err.to_string())),
        duration_ms: 0,
        wait_ms: 0,
        model: Some(engine::format_model_label(&session)),
        provider: Some(session.provider),
        usage: None,
        suppress_notify: false,
        git_base_sha: None,
        git_head_sha: None,
    };
    if let Err(err) = live
        .persist_snapshot(engine, rev, &session, Some(finished_event))
        .await
    {
        tracing::warn!("持久化续跑失败状态出错: {err}");
    }
}

/// 在对话轮次真正投递给驱动（或成功插话）后，统一清除匹配的异步提问并同步刷新摘要与广播 `QuestionResolved`。
/// 父会话代答时严禁越权清空已升级给人工的提问，指定 `target_question_id` 时仅闭合目标提问。
pub(super) async fn resolve_deferred_questions(
    engine: &Engine,
    live: &LiveSession,
    answer: &str,
    actor: DecisionActor,
    target_question_id: Option<&str>,
) {
    // 纯图片消息不得以空串闭合待答异步提问。
    if answer.trim().is_empty() {
        return;
    }
    let is_parent = actor == DecisionActor::ParentSession;
    let (removed, snapshot) = {
        let mut state = live.inner.lock().await;
        let mut removed = Vec::new();
        let state_ref = &mut *state;
        let in_flight = &state_ref.in_flight_deferred_answers;
        state_ref.pending_questions.retain(|q| {
            let allowed_actor = !is_parent || q.awaiting_parent;
            let matched = match target_question_id {
                Some(tid) => q.id == tid,
                // 通用回复不误闭合已有在途/排队正式回答的异步提问。
                None => !in_flight.contains_key(&q.id),
            };
            if q.deferred && allowed_actor && matched {
                removed.push(q.id.clone());
                false
            } else {
                true
            }
        });
        if removed.is_empty() {
            return;
        }
        for qid in &removed {
            state.in_flight_deferred_answers.remove(qid);
        }
        crate::sessions::pump::sync_pending_summary(&mut state);
        state.session.updated_at = now_ms();
        (removed, state.snapshot())
    };
    let (rev, session) = snapshot;
    let mut iter = removed.into_iter();
    if let Some(first_id) = iter.next() {
        let event = Event::QuestionResolved {
            question_id: first_id.clone(),
            answer: answer.to_owned(),
            resolved_by: actor,
        };
        if let Err(err) = live
            .persist_snapshot(engine, rev, &session, Some(event))
            .await
        {
            tracing::warn!(
                session_id = %session.id,
                question_id = %first_id,
                "广播异步提问已解决事件失败: {err}"
            );
        }
    }
    for question_id in iter {
        let event = Event::QuestionResolved {
            question_id: question_id.clone(),
            answer: answer.to_owned(),
            resolved_by: actor,
        };
        if let Err(err) = engine::publish(engine, Some(&session.id), event).await {
            tracing::warn!(
                session_id = %session.id,
                question_id,
                "广播异步提问已解决事件失败: {err}"
            );
        }
    }
}

/// 所有终态走同一条续跑路径。连续投递失败时迭代消费已记账的轮次，避免递归和重复发送。
pub(in crate::sessions) async fn settle_after_turn(
    engine: &Engine,
    live: &Arc<LiveSession>,
) -> Result<(), SessionError> {
    loop {
        let (next, dirty) = {
            let mut state = live.inner.lock().await;
            if state.session.archived {
                drop(state);
                live.detach_if_idle_locked(engine, None).await;
                return Ok(());
            }
            (state.take_next(), state.mcp_dirty)
        };
        if matches!(next, Next::Idle) {
            if dirty {
                live.detach_if_idle_locked(engine, None).await;
            }
            return Ok(());
        }
        let answering_qid = match &next {
            Next::User { msg, .. } => live
                .inner
                .lock()
                .await
                .in_flight_deferred_answers
                .iter()
                .find_map(|(qid, owner)| (owner == &msg.id).then(|| qid.clone())),
            _ => None,
        };
        match launch_next(engine, live, &next, answering_qid.as_deref()).await {
            Ok(()) => return Ok(()),
            Err(LaunchError::BeforeCommit(err)) => {
                park_failed_launch(engine, live, next, &err).await;
                return Err(err);
            }
            Err(LaunchError::Committed {
                err,
                driver_unavailable: true,
            }) => {
                if let Next::User { msg, .. } = &next {
                    live.inner.lock().await.clear_deferred_answer_owner(&msg.id);
                }
                tracing::warn!("排队轮次因驱动不可用投递失败，暂停消费剩余队列：{err}");
                if live.inner.lock().await.mcp_dirty {
                    live.detach_if_idle_locked(engine, None).await;
                }
                return Err(err);
            }
            Err(LaunchError::Committed {
                err,
                driver_unavailable: false,
            }) => {
                if let Next::User { msg, .. } = &next {
                    live.inner.lock().await.clear_deferred_answer_owner(&msg.id);
                }
                tracing::warn!("排队轮次投递失败，继续处理下一项：{err}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::test_support::{TestHub, TestResult};
    use mesh_protocol::{ProviderKind, QuestionRequest};

    #[tokio::test]
    async fn agy_deferred_rejects_queued_image_and_empty_answer_never_resolves() -> TestResult {
        let hub = TestHub::with_mock("q-r2").await?;
        let s = hub
            .create_session(ProviderKind::Mock, None, None, None)
            .await?;
        let live = hub.manager.live_for(&s.id).await?;
        {
            let mut st = live.inner.lock().await;
            st.session.provider = ProviderKind::Agy;
            st.pending_questions.push(QuestionRequest {
                id: "q-def".into(),
                session_id: s.id.clone(),
                items: Vec::new(),
                deferred: true,
                awaiting_parent: false,
                created_at: 1,
            });
        }
        let next = Next::User {
            msg: QueuedMessage {
                id: "m1".into(),
                text: "附带图片".into(),
                images: vec![ImageAttachment {
                    name: "a.png".into(),
                    mime_type: "image/png".into(),
                    data_base64: "YQ==".into(),
                }],
                queued_at: 1,
            },
            resume: true,
        };
        assert!(matches!(
            launch_next(&hub.manager.engine, &live, &next, None).await,
            Err(LaunchError::BeforeCommit(SessionError::InvalidInput(_)))
        ));
        resolve_deferred_questions(
            &hub.manager.engine,
            &live,
            "   ",
            DecisionActor::Human,
            None,
        )
        .await;
        assert_eq!(live.inner.lock().await.pending_questions.len(), 1);
        hub.manager.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn steer_preserves_deferred_when_flagged_distinguishes_persist_err_and_keeps_pause()
    -> TestResult {
        use mesh_protocol::PermissionMode;
        use mesh_providers::{DriverProcessStatus, DriverSession};
        struct OkSteerDriver;
        #[async_trait::async_trait]
        impl DriverSession for OkSteerDriver {
            async fn warm_up(&self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn send_turn(&self, _: TurnInput) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn steer(&self, _: &TurnInput) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn interrupt(&self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn compact(&self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn respond_approval(
                &self,
                _: &str,
                _: mesh_protocol::ApprovalDecision,
            ) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn respond_question(&self, _: &str, _: &str) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn set_model(
                &self,
                _: &str,
                _: Option<&str>,
                _: bool,
                _: bool,
                _: Option<&str>,
            ) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn set_permission(&self, _: PermissionMode) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn process_status(&self) -> DriverProcessStatus {
                DriverProcessStatus {
                    alive: true,
                    pid: None,
                }
            }
            async fn stop(&self) -> Result<(), ProviderError> {
                Ok(())
            }
        }
        let hub = TestHub::with_mock("steer-r4").await?;
        let s = hub
            .create_session(ProviderKind::Mock, None, None, None)
            .await?;
        let live = hub.manager.live_for(&s.id).await?;
        {
            let mut st = live.inner.lock().await;
            st.begin_test_turn("t-s");
            st.session.status = SessionStatus::Running;
            st.driver = Some(Arc::new(OkSteerDriver));
            st.pending_questions.push(QuestionRequest {
                id: "q-keep".into(),
                session_id: s.id.clone(),
                items: Vec::new(),
                deferred: true,
                awaiting_parent: false,
                created_at: 1,
            });
        }
        assert!(matches!(
            try_steer(&hub.manager.engine, &live, "纠偏说明", &[], false).await?,
            SteerOutcome::Steered
        ));
        assert_eq!(live.inner.lock().await.pending_questions.len(), 1);
        hub.store.set_auto_continue_paused(&s.id, true).await?;
        hub.store.set_fail_append_event_for_test(true);
        assert!(matches!(
            try_steer(&hub.manager.engine, &live, "二次插话", &[], false).await?,
            SteerOutcome::SteeredPersistFailed(_)
        ));
        hub.store.set_fail_append_event_for_test(false);
        // 触发 save_session_events_and_resume 真实落盘失败：队列未入队且暂停标记未被误解除。
        live.inner.lock().await.session.context_used = Some(u64::MAX);
        assert!(
            enqueue_with_resume(&hub.manager.engine, &live, "回答".into(), Vec::new(), true)
                .await
                .is_err()
        );
        assert!(hub.store.is_auto_continue_paused(&s.id).await?);
        assert!(live.inner.lock().await.queue.is_empty());
        live.inner.lock().await.session.context_used = None;
        hub.manager.shutdown_all().await;
        Ok(())
    }
}
