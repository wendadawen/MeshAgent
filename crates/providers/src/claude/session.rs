//! Claude Code `DriverSession` 实现：发送轮次、审批与提问回包、热切模型/权限与原生打断。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ErrorCode, ErrorPayload, PermissionMode};
use serde_json::json;
use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

use crate::auto_compact::{ClaudeAutoCompact, parse_claude_launch_auto_compact};
use crate::claude::conn::{ClaudeModelState, ClaudeState};
use crate::claude::control::{
    build_control_request, build_permission_response, build_question_response, build_user_frame,
};
use crate::claude::map::ClaudeTurnParser;
use crate::claude::quota::ClaudeQuotaCache;
use crate::process::redact_mcp_secrets;
use crate::session_kit::{ConnSlot, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags, trim_non_empty};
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
        let external_id = trim_non_empty(spec.external_id.as_deref());
        let (events, rx) = mpsc::unbounded_channel();
        let mut env = Vec::new();
        let mut auto_compact_tokens = None;
        match parse_claude_launch_auto_compact(spec.auto_compact.as_deref()) {
            Some(ClaudeAutoCompact::Disable) => {
                env.push(("DISABLE_AUTO_COMPACT".into(), "1".into()))
            }
            Some(ClaudeAutoCompact::Percent(pct)) => {
                env.push(("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE".into(), pct));
            }
            Some(ClaudeAutoCompact::Tokens(tokens)) => auto_compact_tokens = Some(tokens),
            None => {}
        }
        let parser_ext_id = external_id.clone();
        let state = Arc::new(ClaudeState {
            bin,
            cwd: spec.cwd,
            env,
            mcp_servers: spec.mcp_servers,
            auto_compact_tokens,
            system_prompt: trim_non_empty(spec.system_prompt.as_deref()),
            events,
            external_id: Mutex::new(external_id),
            model_state: Mutex::new(ClaudeModelState {
                model: spec.model,
                context_tier: spec.context_tier,
                effort: spec.effort,
                applied_effort: None,
            }),
            permission: Mutex::new(spec.permission),
            channel: ConnSlot::default(),
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            questions: PendingMap::default(),
            control_waiters: Mutex::new(HashMap::new()),
            parser: Mutex::new(ClaudeTurnParser::new(parser_ext_id)),
            quota_cache,
            flags: TurnFlags::default(),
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

    #[cfg(test)]
    pub(super) fn from_state(state: Arc<ClaudeState>) -> Self {
        Self { state }
    }
}

#[async_trait]
impl DriverSession for ClaudeSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        self.state.flags.try_begin_turn()?;
        self.state.parser.lock().await.reset_turn();

        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            let channel = match state.ensure_channel().await {
                Ok(ch) => ch,
                Err(err) => {
                    if state.flags.is_cancelled() {
                        state.finish_turn(false, true, None, None).await;
                    } else {
                        let detail = redact_mcp_secrets(&err.to_string(), &state.mcp_servers);
                        let error = ErrorPayload::new(ErrorCode::ProviderUnavailable, detail);
                        state.finish_turn(false, false, Some(error), None).await;
                    }
                    return;
                }
            };
            channel.begin_turn().await;
            if state.flags.is_cancelled() {
                state.finish_turn(false, true, None, None).await;
                return;
            }
            let frame = build_user_frame(&input);
            if let Err(err) = channel.send(&frame).await {
                let cancelled = state.flags.is_cancelled();
                let error = (!cancelled).then(|| {
                    let detail = redact_mcp_secrets(&err.to_string(), &state.mcp_servers);
                    ErrorPayload::new(ErrorCode::TurnFailed, detail)
                });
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
        let pending = self
            .state
            .approvals
            .take(approval_id, "未找到待处理的审批请求")
            .await?;
        let reply = build_permission_response(&pending.request_id, decision, &pending.input, false);
        pending.channel.send(&reply).await
    }

    async fn respond_question(&self, question_id: &str, answer: &str) -> Result<(), ProviderError> {
        let pending = self
            .state
            .questions
            .take(question_id, "未找到待回答的提问")
            .await?;
        let reply = build_question_response(
            &pending.request_id,
            &pending.input,
            &pending.question_keys,
            answer,
        );
        pending.channel.send(&reply).await
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        if !self.state.flags.mark_cancelled() {
            return Ok(());
        }
        self.state.cancel_pending_requests(true).await;
        if let Some(ch) = self.state.channel.get_alive().await {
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
        let needs_restart = {
            let mut m = self.state.model_state.lock().await;
            let changed = m.effort != next_effort || m.applied_effort != next_effort;
            if changed {
                m.model = model.to_string();
                m.context_tier = next_tier.clone();
                m.effort = next_effort.clone();
                true
            } else {
                false
            }
        };
        if needs_restart {
            // `--effort` 只能随重启生效：空闲时立即关闭旧进程；运行中留待下一轮 `ensure_channel` 重启，不向将销毁进程发多余控制帧。
            if !self.state.flags.is_active() {
                self.state.channel.shutdown().await;
            }
            return Ok(());
        }
        if let Some(ch) = self.state.channel.get_alive().await
            && !wire_model.is_empty()
        {
            self.state
                .send_control(&ch, json!({ "subtype": "set_model", "model": wire_model }))
                .await?;
        }
        let mut m = self.state.model_state.lock().await;
        m.model = model.to_string();
        m.context_tier = next_tier;
        m.effort = next_effort;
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
        self.state.channel.process_status().await
    }

    async fn warm_up(&self) -> Result<(), ProviderError> {
        self.state.ensure_channel().await?;
        Ok(())
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        self.state.flags.mark_stopped();
        let _ = tokio::time::timeout(STOP_DRAIN_TIMEOUT, self.state.cancel_pending_requests(true))
            .await;
        self.state.channel.shutdown().await;
        Ok(())
    }
}
