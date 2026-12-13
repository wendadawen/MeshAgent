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
        let system_prompt = spec
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let parser_ext_id = external_id.clone();
        let state = Arc::new(ClaudeState {
            bin,
            scope: spec.scope,
            cwd: spec.cwd,
            env,
            mcp_servers: spec.mcp_servers,
            auto_compact_tokens,
            system_prompt,
            events,
            external_id: Mutex::new(external_id),
            model: Mutex::new(spec.model),
            context_tier: Mutex::new(spec.context_tier),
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
        // 与 ACP / Codex 对齐：后台静默预热常驻进程，降低首条消息等待耗时。
        let warm = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(err) = warm.ensure_channel().await {
                tracing::debug!("Claude 后台预热未就绪，将在首轮发送时重试: {err}");
            }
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
                    if state.cancelled.load(Ordering::SeqCst) {
                        state.finish_turn(false, true, None, None).await;
                    } else {
                        let error =
                            ErrorPayload::new(ErrorCode::ProviderUnavailable, err.to_string());
                        state.finish_turn(false, false, Some(error), None).await;
                    }
                    return;
                }
            };
            channel.begin_turn().await;
            if state.cancelled.load(Ordering::SeqCst) {
                state.finish_turn(false, true, None, None).await;
                return;
            }
            let frame = build_user_frame(&input);
            if let Err(err) = channel.send(&frame).await {
                let cancelled = state.cancelled.load(Ordering::SeqCst);
                let error =
                    (!cancelled).then(|| ErrorPayload::new(ErrorCode::TurnFailed, err.to_string()));
                state.finish_turn(false, cancelled, error, None).await;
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
            &pending.question_keys,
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
            let children = ch.turn_children().await;
            let _ = ch.send(&frame).await;
            if let Some(children) = children {
                children.reap().await;
            }
        }
        Ok(())
    }

    async fn set_model(
        &self,
        model: &str,
        effort: Option<&str>,
        _fast: bool,
        _thinking: bool,
        context_tier: Option<&str>,
    ) -> Result<(), ProviderError> {
        let next_effort = effort.map(str::to_string);
        let next_tier = context_tier.map(str::to_string);
        let wire_model = super::claude_wire_model(model, next_tier.as_deref());
        let effort_changed = *self.state.effort.lock().await != next_effort;
        if effort_changed && !self.state.turn_active.load(Ordering::SeqCst) {
            *self.state.model.lock().await = model.to_string();
            *self.state.context_tier.lock().await = next_tier;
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
            && !wire_model.is_empty()
        {
            self.state
                .send_control(&ch, json!({ "subtype": "set_model", "model": wire_model }))
                .await?;
        }
        *self.state.model.lock().await = model.to_string();
        *self.state.context_tier.lock().await = next_tier;
        *self.state.effort.lock().await = next_effort;
        Ok(())
    }

    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError> {
        // 底层 Claude CLI 始终保持 `default` 回调模式，确保 `AskUserQuestion` 在全自动模式下也能弹出提问卡片，
        // 普通工具审批由 `handle_control_request` 按最新 `state.permission` 即时生效。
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
