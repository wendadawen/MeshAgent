//! Claude Code `DriverSession` 实现：发送轮次、审批与提问回包、热切模型/权限与原生打断。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ErrorCode, ErrorPayload, PermissionMode};
use serde_json::json;
use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

use crate::claude::conn::ClaudeState;
use crate::claude::control::{
    build_control_request, build_permission_response, build_question_response, build_user_frame,
    claude_permission_mode,
};
use crate::claude::map::ClaudeTurnParser;
use crate::claude::quota::ClaudeQuotaCache;
use crate::traits::{
    DriverEvent, DriverProcessStatus, DriverSession, ProviderError, SessionLaunchSpec, TurnInput,
};

pub(crate) struct ClaudeSession {
    state: Arc<ClaudeState>,
}

impl ClaudeSession {
    pub(crate) fn open(
        bin: PathBuf,
        spec: SessionLaunchSpec,
        quota_cache: Arc<ClaudeQuotaCache>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let external_id = spec
            .external_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let (events, rx) = mpsc::unbounded_channel();
        if let Some(id) = &external_id {
            let _ = events.send(DriverEvent::ExternalId {
                external_id: id.clone(),
            });
        }
        let mut env = Vec::new();
        let mut auto_compact_tokens = None;
        if let Some(policy) = spec
            .auto_compact
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if policy.eq_ignore_ascii_case("off") {
                env.push(("DISABLE_AUTO_COMPACT".into(), "1".into()));
            } else if let Some(pct) = policy.strip_suffix('%') {
                env.push(("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE".into(), pct.to_owned()));
            } else {
                auto_compact_tokens = Some(policy.to_owned());
            }
        }
        let parser_ext_id = external_id.clone();
        let state = Arc::new(ClaudeState {
            bin,
            cwd: spec.cwd,
            env,
            mcp_servers: spec.mcp_servers,
            auto_compact_tokens,
            events,
            external_id: Mutex::new(external_id),
            model: Mutex::new(spec.model),
            effort: Mutex::new(spec.effort),
            applied_effort: Mutex::new(None),
            permission: Mutex::new(spec.permission),
            channel: Mutex::new(None),
            ready_gate: Mutex::new(()),
            approvals: Mutex::new(HashMap::new()),
            questions: Mutex::new(HashMap::new()),
            control_waiters: Mutex::new(HashMap::new()),
            parser: Mutex::new(ClaudeTurnParser::new(parser_ext_id)),
            quota_cache,
            turn_active: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
        });
        Ok((Self { state }, rx))
    }
}

#[async_trait]
impl DriverSession for ClaudeSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        if self.state.stopped.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        if self
            .state
            .turn_active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(ProviderError::Process("当前已有轮次在执行".into()));
        }
        self.state.cancelled.store(false, Ordering::SeqCst);
        self.state.parser.lock().await.reset_turn();

        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            let channel = match state.ensure_channel().await {
                Ok(ch) => ch,
                Err(err) => {
                    let error = ErrorPayload::new(ErrorCode::ProviderUnavailable, err.to_string());
                    state.finish_turn(false, false, Some(error), None).await;
                    return;
                }
            };
            let frame = build_user_frame(&input);
            if let Err(err) = channel.send(&frame).await {
                let error = ErrorPayload::new(ErrorCode::TurnFailed, err.to_string());
                state.finish_turn(false, false, Some(error), None).await;
            }
        });
        Ok(())
    }

    async fn respond_approval(
        &self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), ProviderError> {
        let pending = self.state.approvals.lock().await.remove(approval_id);
        let Some(pending) = pending else {
            return Err(ProviderError::InvalidInput(format!(
                "未找到待处理的审批请求: {approval_id}"
            )));
        };
        let reply = build_permission_response(&pending.request_id, decision, &pending.input, false);
        pending.channel.send(&reply).await
    }

    async fn respond_question(&self, question_id: &str, answer: &str) -> Result<(), ProviderError> {
        let pending = self.state.questions.lock().await.remove(question_id);
        let Some(pending) = pending else {
            return Err(ProviderError::InvalidInput(format!(
                "未找到待回答的提问: {question_id}"
            )));
        };
        let reply = build_question_response(
            &pending.request_id,
            &pending.input,
            &pending.prompt_key,
            answer,
        );
        pending.channel.send(&reply).await
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        if !self.state.turn_active.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.state.cancelled.store(true, Ordering::SeqCst);
        self.state.cancel_pending_requests(true).await;
        let ch = self.state.channel.lock().await.clone();
        if let Some(ch) = ch
            && !ch.is_closed()
        {
            let frame = build_control_request(
                &Uuid::new_v4().to_string(),
                json!({ "subtype": "interrupt" }),
            );
            let _ = ch.send(&frame).await;
        }
        Ok(())
    }

    async fn set_model(
        &self,
        model: &str,
        effort: Option<&str>,
        _fast: bool,
        _thinking: bool,
    ) -> Result<(), ProviderError> {
        let next_effort = effort.map(str::to_string);
        let effort_changed = *self.state.effort.lock().await != next_effort;
        if effort_changed && !self.state.turn_active.load(Ordering::SeqCst) {
            *self.state.model.lock().await = model.to_string();
            *self.state.effort.lock().await = next_effort;
            let old = self.state.channel.lock().await.take();
            if let Some(ch) = old {
                ch.shutdown().await;
            }
            return Ok(());
        }
        let ch = self.state.channel.lock().await.clone();
        if let Some(ch) = ch
            && !ch.is_closed()
            && !model.trim().is_empty()
        {
            self.state
                .send_control(
                    &ch,
                    json!({ "subtype": "set_model", "model": model.trim() }),
                )
                .await?;
        }
        *self.state.model.lock().await = model.to_string();
        *self.state.effort.lock().await = next_effort;
        Ok(())
    }

    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError> {
        let ch = self.state.channel.lock().await.clone();
        if let Some(ch) = ch
            && !ch.is_closed()
        {
            self.state
                .send_control(
                    &ch,
                    json!({
                        "subtype": "set_permission_mode",
                        "mode": claude_permission_mode(permission),
                    }),
                )
                .await?;
        }
        *self.state.permission.lock().await = permission;
        Ok(())
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        self.send_turn(TurnInput::text("/compact")).await
    }

    async fn process_status(&self) -> DriverProcessStatus {
        let guard = self.state.channel.lock().await;
        match guard.as_ref() {
            Some(ch) if !ch.is_closed() => DriverProcessStatus {
                alive: true,
                pid: ch.pid(),
            },
            _ => DriverProcessStatus {
                alive: false,
                pid: None,
            },
        }
    }

    async fn warm_up(&self) -> Result<(), ProviderError> {
        self.state.ensure_channel().await?;
        Ok(())
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        self.state.stopped.store(true, Ordering::SeqCst);
        self.state.cancelled.store(true, Ordering::SeqCst);
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            self.state.cancel_pending_requests(true),
        )
        .await;
        let ch = self.state.channel.lock().await.take();
        if let Some(ch) = ch {
            ch.shutdown().await;
        }
        Ok(())
    }
}
