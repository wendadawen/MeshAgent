//! 审批与提问裁决及升级：支持人工审批纠偏、父代答异步提问锁外探测与待父请求升级。

use mesh_protocol::QuestionAnswer;
use mesh_protocol::{
    ApprovalDecision, DecisionActor, Event, PermissionMode, ProviderKind, SessionStatus, TurnKind,
};
use uuid::Uuid;

enum Submission<'a> {
    Text(&'a str),
    Items(&'a [QuestionAnswer]),
}

fn answer_error(error: mesh_providers::ProviderError) -> SessionError {
    match error {
        mesh_providers::ProviderError::InvalidInput(message) => SessionError::InvalidInput(message),
        other => provider_err(other),
    }
}

use crate::sessions::SessionError;
use crate::sessions::live::{MAX_LAUNCH_RETRIES, is_busy, provider_err};
use crate::sessions::manager::SessionManager;
use crate::sessions::pump::is_stale_approval_error;
use crate::sessions::queue_state::{check_message_text_bytes, check_queue_enqueue_budget};
use crate::sessions::turn::{
    DeferredSteer, LaunchMode, SteerOutcome, TurnSpec, enqueue_preserving_gate,
    enqueue_with_resume, launch_turn, launch_turn_as, try_steer,
};
use crate::util::now_ms;

impl SessionManager {
    /// 由用户直接响应待处理审批请求（工具审批仅允许人裁决）；拒绝时若附带简短说明，原子转为纠偏指令。
    pub async fn respond_approval(
        &self,
        session_id: &str,
        approval_id: &str,
        decision: ApprovalDecision,
        reason: Option<String>,
    ) -> Result<(), SessionError> {
        let trimmed_reason = (decision == ApprovalDecision::Deny)
            .then(|| reason.as_deref().map(str::trim).filter(|s| !s.is_empty()))
            .flatten()
            .map(str::to_owned);
        if let Some(ref note) = trimmed_reason {
            check_message_text_bytes(note)?;
        }
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let driver = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if !state.pending.iter().any(|item| item.id == approval_id) {
                return Err(SessionError::NotFound(format!("审批不存在: {approval_id}")));
            }
            if let Some(ref note) = trimmed_reason {
                check_queue_enqueue_budget(&state.queue, note.len(), 0)?;
            }
            state.driver.clone()
        };
        let Some(driver) = driver else {
            return Err(SessionError::Provider("会话驱动未就绪".into()));
        };
        if let Err(err) = driver.respond_approval(approval_id, decision).await {
            let msg = err.to_string();
            let stale = live.inner.lock().await.interrupting() || is_stale_approval_error(&msg);
            return Err(if stale {
                SessionError::NotFound(format!("审批请求已失效: {approval_id}"))
            } else {
                provider_err(err)
            });
        }
        // 仅在 SQLite 落盘成功后同步移除内存待决项与切回 Running/Idle，避免失败后内存/DB 永久分裂。
        live.commit_session_event(
            &self.engine,
            Some(Event::ApprovalResolved {
                approval_id: approval_id.to_owned(),
                decision,
            }),
            |state| {
                let mut next = state.session.clone();
                let remaining_approvals = state.pending.iter().any(|item| item.id != approval_id);
                if !remaining_approvals && !state.has_blocking_questions() {
                    next.status = if state.current_turn.is_some() {
                        SessionStatus::Running
                    } else {
                        SessionStatus::Idle
                    };
                }
                let next_pending: Vec<_> = state
                    .pending
                    .iter()
                    .filter(|item| item.id != approval_id)
                    .cloned()
                    .collect();
                next.pending_summary = crate::sessions::pump::compute_visible_pending_summary(
                    &next_pending,
                    &state.pending_questions,
                    &state.in_flight_deferred_answers,
                );
                next.updated_at = now_ms();
                Ok(next)
            },
            |state, saved| {
                state.pending.retain(|item| item.id != approval_id);
                state.flush_wait_if_clear();
                state.session.status = saved.status;
                state
                    .session
                    .pending_summary
                    .clone_from(&saved.pending_summary);
                state.session.updated_at = saved.updated_at;
            },
        )
        .await?;
        if let Some(note) = trimmed_reason {
            // 审批拒绝附言严禁误闭合无关 deferred 提问；若已送达驱动但事件发布失败，绝不二次入队双投递。
            let should_enqueue =
                match try_steer(&self.engine, &live, &note, &[], DeferredSteer::Ignore).await {
                    Ok(SteerOutcome::Steered) => false,
                    Ok(SteerOutcome::SteeredPersistFailed(err)) => {
                        tracing::warn!(
                            session_id,
                            approval_id,
                            "审批拒绝附言已插话送达驱动但落盘失败，跳过排队避免双投递: {err}"
                        );
                        false
                    }
                    Ok(SteerOutcome::NotSteered) => true,
                    Err(err) => {
                        tracing::warn!(
                            session_id,
                            approval_id,
                            "审批已拒绝落库，拒绝附言实时插话失败，降级排队: {err}"
                        );
                        true
                    }
                };
            if should_enqueue
                && let Err(err) =
                    enqueue_preserving_gate(&self.engine, &live, note, Vec::new()).await
            {
                // 审批拒绝已提交至驱动与存储，不再返回 Err 诱发客户端重试误报 NotFound，改为发布可见提示事件。
                tracing::warn!(
                    session_id,
                    approval_id,
                    "审批已拒绝落库，拒绝附言降级入队失败: {err}"
                );
                let _ = crate::sessions::engine::publish(
                    &self.engine,
                    Some(session_id),
                    Event::TextDelta {
                        text: format!(
                            "\n\n[系统提示] 审批已拒绝，但附带说明未能入队（{err}），请重新发送。"
                        ),
                    },
                )
                .await;
            }
        }
        Ok(())
    }

    /// 由用户直接回答待处理提问请求。
    pub async fn respond_question(
        &self,
        session_id: &str,
        question_id: &str,
        answer: &str,
    ) -> Result<(), SessionError> {
        self.respond_question_inner(
            session_id,
            question_id,
            Submission::Text(answer.trim()),
            None,
        )
        .await
    }

    /// 受限入口：在子会话 `action` 锁内复核 `parent_id` 归属后代答子会话提问（不持双锁）。
    pub async fn respond_owned_child_question(
        &self,
        parent_id: &str,
        child_id: &str,
        question_id: &str,
        answer: &str,
    ) -> Result<(), SessionError> {
        self.respond_question_inner(
            child_id,
            question_id,
            Submission::Text(answer.trim()),
            Some(parent_id),
        )
        .await
    }

    pub(crate) async fn respond_question_items(
        &self,
        session_id: &str,
        question_id: &str,
        answers: &[QuestionAnswer],
        parent: Option<&str>,
    ) -> Result<(), SessionError> {
        self.respond_question_inner(session_id, question_id, Submission::Items(answers), parent)
            .await
    }

    async fn respond_question_inner(
        &self,
        session_id: &str,
        question_id: &str,
        submission: Submission<'_>,
        expected_parent: Option<&str>,
    ) -> Result<(), SessionError> {
        let actor = if expected_parent.is_some() {
            DecisionActor::ParentSession
        } else {
            DecisionActor::Human
        };
        let live = if let Some(parent_id) = expected_parent {
            match self
                .load_owned_child_live_for_question(parent_id, session_id, question_id)
                .await?
            {
                Some(live) => live,
                None => return Err(SessionError::NotFound(format!("提问不存在: {question_id}"))),
            }
        } else {
            self.live_for(session_id).await?
        };
        // 先检查归档态，避免已归档会话对空回答误报 InvalidInput。
        if expected_parent.is_none() && live.inner.lock().await.session.archived {
            return Err(SessionError::Archived);
        }
        if let Submission::Text(text) = submission {
            if text.is_empty() {
                return Err(SessionError::InvalidInput("回答不能为空".into()));
            }
            check_message_text_bytes(text)?;
        }
        live.touch().await;
        // 父代答异步提问涉及 CLI 模型授权探测，必须在获取 `child.action` 前完成，避免阻塞打断与归档。
        let mut checked_delegated: Option<(ProviderKind, String)> =
            if let Some(parent_id) = expected_parent {
                let pre = {
                    let state = live.inner.lock().await;
                    Self::check_owned_child(&state.session, parent_id)?;
                    // 阻塞与异步待父提问均须核验模型派工授权，防部分撤销后父仍可代答失权子会话（V50-119）。
                    state
                        .pending_questions
                        .iter()
                        .any(|item| item.id == question_id && item.awaiting_parent)
                        .then(|| (state.session.provider, state.session.model.clone()))
                };
                if let Some((provider, model)) = pre {
                    if !self.is_model_delegated(provider, &model).await? {
                        // 子会话切换至未授权厂商/模型后立即升级待父提问为人裁决，避免父无权答且人工不可见的僵局。
                        let _ = self.escalate_request(session_id, question_id).await;
                        return Err(SessionError::InvalidInput(format!(
                            "模型 {}:{} 未获全局派工授权或当前不可用",
                            provider.as_str(),
                            model
                        )));
                    }
                    Some((provider, model))
                } else {
                    None
                }
            } else {
                None
            };
        let (_action, driver, is_deferred, is_top_level, items) = loop {
            let action = live.action.lock().await;
            let inspect = {
                let state = live.inner.lock().await;
                if let Some(parent_id) = expected_parent {
                    Self::check_owned_child(&state.session, parent_id)?;
                } else if state.session.archived {
                    return Err(SessionError::Archived);
                }
                let Some(item) = state
                    .pending_questions
                    .iter()
                    .find(|item| item.id == question_id)
                else {
                    return Err(SessionError::NotFound(format!("提问不存在: {question_id}")));
                };
                if expected_parent.is_some() && !item.awaiting_parent {
                    return Err(SessionError::InvalidInput(
                        "该提问已升级给人处理，父会话无权再裁决".into(),
                    ));
                }
                if item.deferred && state.in_flight_deferred_answers.contains_key(question_id) {
                    return Err(SessionError::Busy);
                }
                if item.deferred && expected_parent.is_some() && is_busy(state.session.status) {
                    return Err(SessionError::Busy);
                }
                let need_probe = expected_parent.is_some()
                    && item.awaiting_parent
                    && checked_delegated.as_ref().is_none_or(|(p, m)| {
                        *p != state.session.provider || m != &state.session.model
                    });
                if need_probe {
                    Err((state.session.provider, state.session.model.clone()))
                } else {
                    Ok((
                        state.driver.clone(),
                        item.deferred,
                        state.session.parent_id.is_none(),
                        item.items.clone(),
                    ))
                }
            };
            match inspect {
                Ok((driver, is_deferred, is_top_level, items)) => {
                    break (action, driver, is_deferred, is_top_level, items);
                }
                Err((provider, model)) => {
                    drop(action);
                    if !self.is_model_delegated(provider, &model).await? {
                        let _ = self.escalate_request(session_id, question_id).await;
                        return Err(SessionError::InvalidInput(format!(
                            "模型 {}:{} 未获全局派工授权或当前不可用",
                            provider.as_str(),
                            model
                        )));
                    }
                    checked_delegated = Some((provider, model));
                }
            }
        };
        let single;
        let summary;
        let (answers, answer) = match submission {
            Submission::Text(text) if is_deferred => (&[][..], text),
            Submission::Text(text) => {
                let [item] = items.as_slice() else {
                    return Err(SessionError::InvalidInput("多题请逐题提交回答".into()));
                };
                single = [QuestionAnswer {
                    item_id: item.id.clone(),
                    option_ids: Vec::new(),
                    text: text.into(),
                }];
                (&single[..], text)
            }
            Submission::Items(answers) => {
                summary =
                    mesh_providers::question_summary(&items, answers).map_err(answer_error)?;
                (answers, summary.as_str())
            }
        };
        check_message_text_bytes(answer)?;
        if let Some(parent_id) = expected_parent {
            let parent = self.ensure_active_top_parent(parent_id).await?;
            let child_perm = live.inner.lock().await.session.permission;
            if parent.permission != PermissionMode::Auto && child_perm == PermissionMode::Auto {
                return Err(SessionError::InvalidInput(
                    "Ask 模式父会话无权代答 Auto 模式子会话提问".into(),
                ));
            }
        }
        // 父代答异步提问（Codex / ACP）需以新协作轮次续跑；
        // 先校验派工权限并占父级并发槽位，再于 `child.action` 锁外预热驱动，返回后持 `archive_locks[parent_id] -> child.action` 复核授权与模型一致性。
        if is_deferred && let Some(parent_id) = expected_parent {
            let child_snapshot = live.inner.lock().await.session.clone();
            let slot = self
                .acquire_child_dispatch_slot(parent_id, &child_snapshot)
                .await?;
            let (expected_provider, expected_model) =
                (child_snapshot.provider, child_snapshot.model.clone());
            drop(_action);
            let archive_lock = self.archive_locks.get_or_create(parent_id);
            let (_archive_guard, _reacquired) = {
                let mut acquired = None;
                for _ in 0..=MAX_LAUNCH_RETRIES {
                    live.ensure_driver(&self.engine).await?;
                    let archive_guard = archive_lock.lock().await;
                    let action = live.action.lock().await;
                    let has_driver = {
                        let mut state = live.inner.lock().await;
                        Self::check_owned_child(&state.session, parent_id)?;
                        let ok = state.driver.is_some();
                        if ok {
                            state.mark_active(now_ms());
                        }
                        ok
                    };
                    if !has_driver {
                        continue;
                    }
                    // 双锁内仅查探测缓存，未命中则释放双锁探测后再复核。
                    match self
                        .is_model_delegated_cached(expected_provider, &expected_model)
                        .await?
                    {
                        Some(true) => {
                            acquired = Some((archive_guard, action));
                            break;
                        }
                        Some(false) => {
                            return Err(SessionError::InvalidInput(format!(
                                "模型 {}:{} 未获全局派工授权或当前不可用",
                                expected_provider.as_str(),
                                expected_model
                            )));
                        }
                        None => {
                            drop(action);
                            drop(archive_guard);
                            if !self
                                .is_model_delegated(expected_provider, &expected_model)
                                .await?
                            {
                                return Err(SessionError::InvalidInput(format!(
                                    "模型 {}:{} 未获全局派工授权或当前不可用",
                                    expected_provider.as_str(),
                                    expected_model
                                )));
                            }
                        }
                    }
                }
                acquired.ok_or_else(|| SessionError::Provider("会话驱动未就绪".into()))?
            };
            let parent = self.ensure_active_top_parent(parent_id).await?;
            {
                let state = live.inner.lock().await;
                Self::check_owned_child(&state.session, parent_id)?;
                if parent.permission != PermissionMode::Auto
                    && state.session.permission == PermissionMode::Auto
                {
                    return Err(SessionError::InvalidInput(
                        "Ask 模式父会话无权代答 Auto 模式子会话提问".into(),
                    ));
                }
                if state.session.provider != expected_provider
                    || state.session.model != expected_model
                {
                    return Err(SessionError::Busy);
                }
                if is_busy(state.session.status)
                    || state.in_flight_deferred_answers.contains_key(question_id)
                {
                    return Err(SessionError::Busy);
                }
                let still_awaiting = state
                    .pending_questions
                    .iter()
                    .any(|item| item.id == question_id && item.deferred && item.awaiting_parent);
                if !still_awaiting {
                    return Err(SessionError::NotFound(format!("提问不存在: {question_id}")));
                }
            }
            // 在 `archive_locks[parent_id] -> child.action` 临界区内分配轮号，避免预热放锁窗口产生 UNIQUE 冲突脏回合。
            let dispatch = self
                .next_collab_dispatch(parent_id, session_id, Uuid::new_v4())
                .await?;
            let spec = TurnSpec::collab(TurnKind::Chat, answer, dispatch)
                .with_answering_question(question_id);
            launch_turn_as(&self.engine, &live, spec, LaunchMode::Warm).await?;
            drop(slot);
            return Ok(());
        }
        if is_deferred {
            if is_busy(live.inner.lock().await.session.status) {
                {
                    let state = live.inner.lock().await;
                    check_queue_enqueue_budget(&state.queue, answer.len(), 0)?;
                }
                // 先解除协作暂停再优先走原生实时插话（如 Codex `turn/steer`），避免回答异步提问却被丢进排队栏并残留首页待处理。
                self.clear_auto_continue_paused(session_id, is_top_level)
                    .await?;
                match try_steer(
                    &self.engine,
                    &live,
                    answer,
                    &[],
                    DeferredSteer::AnswerQuestion(question_id),
                )
                .await?
                {
                    SteerOutcome::Steered => return Ok(()),
                    SteerOutcome::SteeredPersistFailed(err) => return Err(err),
                    SteerOutcome::NotSteered => {}
                }
                // 驱动不支持实时插话或当前队列搁置时退回排队；同步占位并清掉该提问的首页待处理摘要，
                // 真正 deliver() 后再发 QuestionResolved，若取消排队则自动恢复待处理摘要。
                let qid = enqueue_with_resume(
                    &self.engine,
                    &live,
                    answer.to_owned(),
                    Vec::new(),
                    is_top_level,
                )
                .await?;
                let snapshot = {
                    let mut state = live.inner.lock().await;
                    state
                        .in_flight_deferred_answers
                        .insert(question_id.to_owned(), qid);
                    let prev = state.session.pending_summary.clone();
                    crate::sessions::pump::sync_pending_summary(&mut state);
                    (state.session.pending_summary != prev).then(|| {
                        state.session.updated_at = now_ms();
                        state.snapshot()
                    })
                };
                if let Some((rev, session)) = snapshot {
                    let _ = live
                        .persist_snapshot(&self.engine, rev, &session, None)
                        .await;
                }
            } else {
                let spec = TurnSpec::chat(answer, Vec::new(), is_top_level)
                    .with_answering_question(question_id);
                launch_turn(&self.engine, &live, spec).await?;
            }
            return Ok(());
        }
        let Some(driver) = driver else {
            return Err(SessionError::Provider("会话驱动未就绪".into()));
        };
        driver
            .respond_question(question_id, answers)
            .await
            .map_err(answer_error)?;
        // 仅在 SQLite 落盘成功后同步移除内存待决提问与切回 Running/Idle，避免失败后内存/DB 永久分裂。
        live.commit_session_event(
            &self.engine,
            Some(Event::QuestionResolved {
                question_id: question_id.to_owned(),
                answer: answer.to_owned(),
                resolved_by: actor,
            }),
            |state| {
                let mut next = state.session.clone();
                let next_questions: Vec<_> = state
                    .pending_questions
                    .iter()
                    .filter(|item| item.id != question_id)
                    .cloned()
                    .collect();
                let has_blocking = next_questions.iter().any(|q| !q.deferred);
                if state.pending.is_empty() && !has_blocking {
                    next.status = if state.current_turn.is_some() {
                        SessionStatus::Running
                    } else {
                        SessionStatus::Idle
                    };
                }
                next.pending_summary = crate::sessions::pump::compute_visible_pending_summary(
                    &state.pending,
                    &next_questions,
                    &state.in_flight_deferred_answers,
                );
                next.updated_at = now_ms();
                Ok(next)
            },
            |state, saved| {
                state
                    .pending_questions
                    .retain(|item| item.id != question_id);
                state.flush_wait_if_clear();
                state.session.status = saved.status;
                state
                    .session
                    .pending_summary
                    .clone_from(&saved.pending_summary);
                state.session.updated_at = saved.updated_at;
            },
        )
        .await?;
        Ok(())
    }
}
