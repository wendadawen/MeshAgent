//! 驱动审批与提问事件处理：统一处理内置总控免审、待决入队、人工等待计时与事件广播。

use mesh_protocol::{ApprovalRequest, Event, QuestionItem, QuestionRequest, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine::Engine;
use crate::sessions::live::{LiveSession, LiveState, provider_err};
use crate::util::now_ms;

/// 根据当前挂起审批/提问刷新会话的一句话待处理摘要（纯运行态，不落盘）。
pub(in crate::sessions) fn sync_pending_summary(state: &mut LiveState) {
    state.session.pending_summary =
        compute_pending_summary(&state.pending, &state.pending_questions);
}

pub(in crate::sessions) fn compute_pending_summary(
    pending: &[ApprovalRequest],
    questions: &[QuestionRequest],
) -> Option<String> {
    if let Some(req) = pending.first() {
        let tool = req.tool_name.trim();
        let detail = compact_line(&req.summary, 64);
        let text = match (tool.is_empty(), detail.is_empty()) {
            (false, false) => format!("{tool} · {detail}"),
            (false, true) => tool.to_owned(),
            (true, false) => detail,
            (true, true) => "等待确认".to_owned(),
        };
        return Some(text);
    }
    let q = questions.iter().find(|item| !item.awaiting_parent)?;
    let line = compact_line(&q.summary(), 72);
    Some(if line.is_empty() {
        "等待回答".to_owned()
    } else {
        line
    })
}

fn compact_line(raw: &str, max_chars: usize) -> String {
    let joined = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = joined.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// 判断底层驱动回报审批失败是否源于审批已失效/被取消（而非进程级致命故障）。
pub(in crate::sessions) fn is_stale_approval_error(msg: &str) -> bool {
    msg.contains("失效")
        || msg.contains("不存在")
        || msg.contains("未找到待处理")
        || msg.contains("已取消")
}

pub(super) async fn on_approval(
    engine: &Engine,
    live: &LiveSession,
    approval_id: String,
    tool_name: String,
    summary: String,
    detail: Option<String>,
) -> Result<(), SessionError> {
    // 无活跃回合时优先忽略孤立审批（包括免审工具），防止免审分支报错触发 abort_pump 误杀健康常驻驱动。
    if live.inner.lock().await.current_turn.is_none() {
        tracing::warn!(
            session_id = %live.id,
            approval_id,
            "无活跃回合时收到审批请求，已忽略以防会话卡死"
        );
        return Ok(());
    }
    // 仅由装配层注入的精确白名单校验器决定是否免审放行内置总控工具，禁止子串模糊匹配与跨层硬编码。
    let auto_allow = {
        let checker = engine.auto_approve_tool.read().await.clone();
        if let Some(check) = checker {
            let session = live.inner.lock().await.session.clone();
            check(&session, &tool_name)
        } else {
            false
        }
    };
    if auto_allow {
        let driver = {
            let state = live.inner.lock().await;
            if state.current_turn.is_none() || state.interrupting() {
                tracing::debug!(
                    session_id = %live.id,
                    approval_id,
                    "回合已结束或正在打断，跳过内置工具自动审批"
                );
                return Ok(());
            }
            state
                .driver
                .clone()
                .ok_or_else(|| SessionError::Provider("自动审批时驱动未就绪".into()))?
        };
        // 无法确定响应是否已被底层消费，不盲目重试或重复提交人工审批；
        // 打断/收尾期或审批已失效导致的回报失败不得触发 abort_pump 误杀健康驱动。
        if let Err(err) = driver
            .respond_approval(&approval_id, mesh_protocol::ApprovalDecision::Allow)
            .await
        {
            let msg = err.to_string();
            let graceful = {
                let state = live.inner.lock().await;
                state.current_turn.is_none() || state.interrupting()
            } || is_stale_approval_error(&msg);
            if graceful {
                tracing::warn!(
                    session_id = %live.id,
                    approval_id,
                    "内置工具自动审批回报失败（回合中断或请求已失效），保留健康驱动: {msg}"
                );
                return Ok(());
            }
            return Err(provider_err(err));
        }
        return Ok(());
    }
    let ((rev, session), request) = {
        let mut state = live.inner.lock().await;
        if state.current_turn.is_none() {
            tracing::warn!(
                session_id = %live.id,
                approval_id,
                "无活跃回合时收到审批请求，已忽略以防会话卡死"
            );
            return Ok(());
        }
        let mut request = ApprovalRequest {
            id: approval_id,
            session_id: state.session.id.clone(),
            tool_name,
            summary,
            detail,
            created_at: now_ms(),
        };
        if let Some(old) = state.pending.iter_mut().find(|old| old.id == request.id) {
            request.created_at = old.created_at;
            if *old == request {
                return Ok(());
            }
            old.clone_from(&request);
        } else {
            state.pending.push(request.clone());
        }
        state.mark_wait_start();
        state.session.status = SessionStatus::WaitingApproval;
        sync_pending_summary(&mut state);
        state.session.updated_at = now_ms();
        (state.snapshot(), request)
    };
    live.persist_snapshot(
        engine,
        rev,
        &session,
        Some(Event::ApprovalRequested { request }),
    )
    .await
}

pub(super) async fn on_question(
    engine: &Engine,
    live: &LiveSession,
    question_id: String,
    items: Vec<QuestionItem>,
    deferred: bool,
) -> Result<(), SessionError> {
    let has_team_router = engine.extra_mcps.read().await.is_some();
    live.commit_session_built_event(
        engine,
        |state| {
            let existing_idx = state
                .pending_questions
                .iter()
                .position(|old| old.id == question_id);
            let effective_deferred = existing_idx
                .map(|idx| state.pending_questions[idx].deferred)
                .unwrap_or(deferred);
            if !effective_deferred && state.current_turn.is_none() {
                tracing::warn!(
                    session_id = %live.id,
                    question_id,
                    "无活跃回合时收到阻塞提问，已忽略以防会话卡死"
                );
                return Ok(None);
            }
            let awaiting_parent =
                has_team_router && state.dispatched() && state.session.parent_id.is_some();
            let mut request = QuestionRequest {
                id: question_id,
                session_id: state.session.id.clone(),
                items,
                deferred,
                awaiting_parent,
                created_at: now_ms(),
            };
            let mut preview_questions = state.pending_questions.clone();
            if let Some(idx) = existing_idx {
                let old = &preview_questions[idx];
                // 同 ID 刷新仅更新问题内容，保留首次等待方式与已上报状态。
                request.created_at = old.created_at;
                request.awaiting_parent = old.awaiting_parent;
                request.deferred = old.deferred;
                if *old == request {
                    return Ok(None);
                }
                preview_questions[idx].clone_from(&request);
            } else {
                preview_questions.push(request.clone());
            }
            let mut candidate = state.session.clone();
            if !request.deferred {
                candidate.status = SessionStatus::WaitingApproval;
            } else if state.current_turn.is_none()
                && !state.session.archived
                && state.session.parent_id.is_none()
                && !request.awaiting_parent
            {
                // 空闲态收到异步提问保持 Idle 以避免阻断回复或切换，但置未读提醒用户。
                candidate.unread = true;
            }
            candidate.pending_summary = compute_pending_summary(&state.pending, &preview_questions);
            candidate.updated_at = now_ms();
            Ok(Some((
                candidate,
                Some(Event::QuestionRequested {
                    request: request.clone(),
                }),
                request,
            )))
        },
        |state, candidate, request| {
            if let Some(old) = state
                .pending_questions
                .iter_mut()
                .find(|q| q.id == request.id)
            {
                *old = request.clone();
            } else {
                state.pending_questions.push(request.clone());
            }
            if !request.deferred {
                state.mark_wait_start();
                state.session.status = SessionStatus::WaitingApproval;
            } else if candidate.unread {
                state.session.unread = true;
            }
            sync_pending_summary(state);
            state.session.updated_at = candidate.updated_at;
        },
    )
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::test_support::{TestHub, TestResult};
    use mesh_protocol::ProviderKind;
    use std::sync::Arc;

    async fn harness() -> TestResult<(TestHub, Arc<LiveSession>)> {
        let hub = TestHub::with_mock("pump").await?;
        let s = hub
            .create_session(ProviderKind::Mock, None, None, None)
            .await?;
        let live = hub.manager.live_for(&s.id).await?;
        Ok((hub, live))
    }

    #[tokio::test]
    async fn repeated_requests_are_idempotent_and_auto_approval_requires_a_driver() -> TestResult {
        let (hub, live) = harness().await?;
        let engine = &hub.manager.engine;
        live.inner.lock().await.begin_test_turn("t");
        for summary in ["原始", "新参数", "新参数"] {
            on_approval(
                engine,
                &live,
                "a".into(),
                "Read".into(),
                summary.into(),
                None,
            )
            .await?;
            on_question(engine, &live, "q".into(), vec![], false).await?;
        }
        {
            let state = live.inner.lock().await;
            assert_eq!(state.pending.len(), 1);
            assert_eq!(state.pending[0].summary, "新参数");
            assert_eq!(state.pending_questions.len(), 1);
            assert_eq!(state.session.status, SessionStatus::WaitingApproval);
        }
        *engine.auto_approve_tool.write().await = Some(Arc::new(|_, _| true));
        assert!(matches!(
            on_approval(
                engine,
                &live,
                "auto".into(),
                "Read".into(),
                String::new(),
                None
            )
            .await,
            Err(SessionError::Provider(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn failed_driver_event_ends_turn_once_and_parks_queued_work() -> TestResult {
        use crate::sessions::queue_state::QueueGate;
        use mesh_protocol::QueuedMessage;
        use mesh_providers::DriverEvent;
        let (hub, live) = harness().await?;
        let manager = &hub.manager;
        let generation = {
            let mut state = live.inner.lock().await;
            state.begin_test_turn("t");
            state.queue.push_back(QueuedMessage {
                id: "queued".into(),
                text: "续跑".into(),
                images: vec![],
                queued_at: 1,
            });
            state.driver_gen
        };
        *manager.engine.auto_approve_tool.write().await = Some(Arc::new(|_, _| true));
        let mut events = manager.subscribe();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(DriverEvent::ApprovalRequested {
            approval_id: "auto".into(),
            tool_name: "Read".into(),
            summary: String::new(),
            detail: None,
        })?;
        tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        })?;
        drop(tx);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            super::super::run_pump(rx, manager.engine.clone(), live.clone(), generation, None),
        )
        .await?;
        let mut finishes = vec![];
        while let Ok(env) = events.try_recv() {
            if let Event::TurnFinished { ok, .. } = env.event {
                finishes.push(ok);
            }
        }
        assert_eq!(finishes, [false]);
        let state = live.inner.lock().await;
        assert_eq!(state.session.status, SessionStatus::Error);
        assert_eq!(state.gate, QueueGate::Held);
        assert_eq!(state.queue.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn approval_and_blocking_question_without_active_turn_are_ignored() -> TestResult {
        let (hub, live) = harness().await?;
        let engine = &hub.manager.engine;

        on_approval(
            engine,
            &live,
            "ap-orphan".into(),
            "Shell".into(),
            "孤立审批".into(),
            None,
        )
        .await?;
        on_question(engine, &live, "q-orphan".into(), vec![], false).await?;
        {
            let state = live.inner.lock().await;
            assert!(state.pending.is_empty());
            assert!(state.pending_questions.is_empty());
            assert_eq!(state.session.status, SessionStatus::Idle);
        }

        // 异步提问（deferred: true）不切忙态，无活跃回合仍正常接受。
        on_question(engine, &live, "q-def".into(), vec![], true).await?;
        let state = live.inner.lock().await;
        assert_eq!(state.pending_questions.len(), 1);
        assert!(state.pending_questions[0].deferred);
        assert_eq!(state.session.status, SessionStatus::Idle);
        Ok(())
    }

    #[tokio::test]
    async fn driver_closed_while_busy_without_active_turn_recovers_to_error_and_clears_pending()
    -> TestResult {
        let (hub, live) = harness().await?;
        let manager = &hub.manager;
        let mut events = manager.subscribe();
        let generation = {
            let mut state = live.inner.lock().await;
            state.session.status = SessionStatus::WaitingApproval;
            state.session.process_alive = true;
            state.pending.push(ApprovalRequest {
                id: "ap-stale".into(),
                session_id: live.id.clone(),
                tool_name: "Shell".into(),
                summary: "残留审批".into(),
                detail: None,
                created_at: 1,
            });
            state.pending_questions.push(QuestionRequest {
                id: "q-stale".into(),
                session_id: live.id.clone(),
                items: vec![],
                deferred: false,
                awaiting_parent: false,
                created_at: 1,
            });
            sync_pending_summary(&mut state);
            state.driver_gen
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(tx);
        super::super::run_pump(rx, manager.engine.clone(), live.clone(), generation, None).await;

        let state = live.inner.lock().await;
        assert_eq!(state.session.status, SessionStatus::Error);
        assert!(!state.session.process_alive);
        assert!(state.pending.is_empty());
        assert!(state.pending_questions.is_empty());
        assert!(state.session.pending_summary.is_none());
        drop(state);

        let mut saw_error = false;
        while let Ok(env) = events.try_recv() {
            if matches!(
                &env.event,
                Event::SessionUpdated { session }
                    if session.status == SessionStatus::Error && session.pending_summary.is_none()
            ) {
                saw_error = true;
            }
        }
        assert!(saw_error, "无活跃回合忙态兜底必须持久化广播 Error 快照");
        Ok(())
    }

    #[tokio::test]
    async fn auto_approval_failure_during_interrupt_or_stale_keeps_driver_alive() -> TestResult {
        use mesh_providers::{DriverEvent, DriverProcessStatus, DriverSession, ProviderError};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct StubDriver {
            err_msg: &'static str,
            stops: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl DriverSession for StubDriver {
            async fn warm_up(&self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn send_turn(
                &self,
                _input: mesh_providers::TurnInput,
            ) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn steer(&self, _input: &mesh_providers::TurnInput) -> Result<(), ProviderError> {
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
                _approval_id: &str,
                _decision: mesh_protocol::ApprovalDecision,
            ) -> Result<(), ProviderError> {
                Err(ProviderError::Process(self.err_msg.into()))
            }
            async fn respond_question(
                &self,
                _question_id: &str,
                _answer: &str,
            ) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn set_model(
                &self,
                _model: &str,
                _effort: Option<&str>,
                _fast: bool,
                _thinking: bool,
                _context_tier: Option<&str>,
            ) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn set_permission(
                &self,
                _permission: mesh_protocol::PermissionMode,
            ) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn process_status(&self) -> DriverProcessStatus {
                DriverProcessStatus {
                    alive: true,
                    pid: None,
                }
            }
            async fn stop(&self) -> Result<(), ProviderError> {
                self.stops.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        for (interrupting, err_msg, want_ok, want_interrupted) in [
            (true, "broken pipe on cancelled turn", false, true),
            (false, "未找到待处理的审批请求", true, false),
        ] {
            let (hub, live) = harness().await?;
            let manager = &hub.manager;
            let stops = Arc::new(AtomicUsize::new(0));
            let generation = {
                let mut state = live.inner.lock().await;
                state.begin_test_turn("t-auto");
                if let Some(turn) = state.current_turn.as_mut() {
                    turn.interrupting = interrupting;
                }
                state.session.status = SessionStatus::Running;
                state.driver = Some(Arc::new(StubDriver {
                    err_msg,
                    stops: Arc::clone(&stops),
                }));
                state.driver_gen
            };
            *manager.engine.auto_approve_tool.write().await = Some(Arc::new(|_, _| true));
            let mut events = manager.subscribe();
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            tx.send(DriverEvent::ApprovalRequested {
                approval_id: "ap-auto".into(),
                tool_name: "mesh_team_list_models".into(),
                summary: String::new(),
                detail: None,
            })?;
            tx.send(DriverEvent::TurnFinished {
                ok: want_ok,
                interrupted: want_interrupted,
                error: None,
                usage: None,
            })?;
            let pump_task = tokio::spawn(super::super::run_pump(
                rx,
                manager.engine.clone(),
                live.clone(),
                generation,
                None,
            ));
            let finish = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    let env = events.recv().await?;
                    if let Event::TurnFinished {
                        ok, interrupted, ..
                    } = env.event
                    {
                        return Ok::<_, tokio::sync::broadcast::error::RecvError>((
                            ok,
                            interrupted,
                        ));
                    }
                }
            })
            .await??;
            assert_eq!(finish, (want_ok, want_interrupted));
            assert_eq!(stops.load(Ordering::SeqCst), 0);
            {
                let state = live.inner.lock().await;
                assert_eq!(state.session.status, SessionStatus::Idle);
                assert!(state.driver.is_some());
            }
            drop(tx);
            pump_task.await?;
            assert_eq!(stops.load(Ordering::SeqCst), 0);
        }
        Ok(())
    }
}
