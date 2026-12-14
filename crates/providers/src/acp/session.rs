//! ACP `DriverSession` 实现：后台预热、轮次执行、图片透传、交互审批回包与原生打断。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ErrorCode, ErrorPayload, PermissionMode, TurnUsage};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::debug;

use crate::acp::AcpAdapter;
use crate::acp::conn::{AcpState, DesiredModel};
use crate::acp::map::{build_prompt_blocks_with_runtime, parse_prompt_usage, permission_outcome};
use crate::acp::models::AcpModel;
use crate::acp::prompt::ActivePrompt;
use crate::process::redact_mcp_secrets;
use crate::session_kit::{ConnSlot, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags, trim_non_empty};
use crate::traits::{
    DriverEvent, DriverProcessStatus, DriverSession, ProviderError, SessionLaunchSpec, TurnInput,
};

/// 对外暴露的 ACP 常驻会话句柄。
pub(crate) struct AcpSession {
    state: Arc<AcpState>,
    cancel_grace: Duration,
}

impl AcpSession {
    pub(crate) fn open(
        adapter: Arc<dyn AcpAdapter>,
        cached_models: Arc<Mutex<Vec<AcpModel>>>,
        spec: SessionLaunchSpec,
    ) -> Result<(Self, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let (events, rx) = mpsc::unbounded_channel();
        let state = Arc::new(AcpState {
            adapter,
            cached_models,
            cwd: spec.cwd,
            mcp_servers: spec.mcp_servers,
            system_prompt: trim_non_empty(spec.system_prompt.as_deref()),
            events,
            external_id: Mutex::new(trim_non_empty(spec.external_id.as_deref())),
            desired_model: Mutex::new(DesiredModel {
                model: spec.model,
                effort: spec.effort,
                fast: spec.fast,
                thinking: spec.thinking,
                context_tier: spec.context_tier,
            }),
            known_models: Mutex::new(Vec::new()),
            permission: Mutex::new(spec.permission),
            conn: ConnSlot::default(),
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            flags: TurnFlags::default(),
            active_prompt: Mutex::new(None),
            used_allow_always: AtomicBool::new(false),
        });

        let warm = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(err) = warm.ensure_ready().await {
                debug!("ACP 后台预热未就绪，将在首轮发送时重试: {err}");
            }
        });

        Ok((
            Self {
                state,
                cancel_grace: Duration::from_secs(5),
            },
            rx,
        ))
    }
}

#[async_trait]
impl DriverSession for AcpSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        let turn_gen = self.state.flags.try_begin_turn()?;
        let cancel_grace = self.cancel_grace;
        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            run_turn(state, input, turn_gen, cancel_grace).await;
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
        if decision == ApprovalDecision::Allow && pending.allow_is_always {
            self.state.used_allow_always.store(true, Ordering::SeqCst);
        }
        let outcome = permission_outcome(
            decision,
            pending.allow_option_id.as_deref(),
            pending.deny_option_id.as_deref(),
        );
        pending.rpc.reply_ok(pending.rpc_id, outcome).await
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        let Some(turn_gen) = self.state.flags.mark_cancelled() else {
            return Ok(());
        };
        {
            let mut active = self.state.active_prompt.lock().await;
            if self.state.flags.current() != Some(turn_gen) {
                return Ok(());
            }
            if let Some(prompt) = active.as_mut() {
                prompt.discard_error_frame();
            }
        }
        self.state.cancel_pending_approvals().await;
        if let Some(live) = self.state.conn.get_alive().await
            && self.state.flags.current() == Some(turn_gen)
        {
            let children = live.rpc.turn_children().await;
            if self.state.flags.current() == Some(turn_gen) {
                let _ = live
                    .rpc
                    .notify("session/cancel", json!({ "sessionId": live.session_id }))
                    .await;
            }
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
        fast: bool,
        thinking: bool,
        context_tier: Option<&str>,
    ) -> Result<(), ProviderError> {
        *self.state.desired_model.lock().await = DesiredModel {
            model: model.to_string(),
            effort: effort.map(str::to_string),
            fast,
            thinking,
            context_tier: context_tier.map(str::to_string),
        };
        if !self.state.flags.is_active()
            && let Some(live) = self.state.conn.get_alive().await
        {
            self.state.sync_model(&live).await?;
        }
        Ok(())
    }

    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError> {
        *self.state.permission.lock().await = permission;
        if !self.state.flags.is_active() {
            self.state.reset_allow_always_conn().await;
        }
        Ok(())
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        if !self.state.adapter.native_compact() {
            return Err(ProviderError::Unsupported(
                "当前 Agent 不支持原生手动压缩".into(),
            ));
        }
        self.send_turn(TurnInput::text("/compact")).await
    }

    async fn process_status(&self) -> DriverProcessStatus {
        self.state.conn.process_status().await
    }

    async fn warm_up(&self) -> Result<(), ProviderError> {
        self.state.ensure_ready().await?;
        Ok(())
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        self.state.flags.mark_stopped();
        self.state.active_prompt.lock().await.take();
        let _ =
            tokio::time::timeout(STOP_DRAIN_TIMEOUT, self.state.cancel_pending_approvals()).await;
        self.state.conn.shutdown().await;
        Ok(())
    }
}

async fn run_turn(state: Arc<AcpState>, input: TurnInput, turn_gen: u64, cancel_grace: Duration) {
    let outcome = execute_turn(&state, &input, turn_gen, cancel_grace).await;
    let prompt = state.active_prompt.lock().await.take();
    state.cancel_pending_approvals().await;

    let (ok, interrupted, error, usage) = match outcome {
        Ok((stop_reason, usage)) if stop_reason == "cancelled" || state.flags.is_cancelled() => {
            (false, true, None, usage)
        }
        Ok((_, usage)) => {
            let error = prompt.and_then(ActivePrompt::finish).map(|frame| {
                ErrorPayload::new(
                    frame.code,
                    redact_mcp_secrets(frame.detail.trim(), &state.mcp_servers),
                )
            });
            (error.is_none(), false, error, usage)
        }
        Err(_) if state.flags.is_cancelled() => (false, true, None, None),
        Err(err) => {
            let conn_closed = match prompt.as_ref() {
                Some(p) => p.connection_closed(),
                None => {
                    matches!(err, ProviderError::Process(_))
                        && state.conn.get_alive().await.is_none()
                }
            };
            let error = if let Some(frame) = prompt.and_then(ActivePrompt::take_error_frame) {
                ErrorPayload::new(
                    frame.code,
                    redact_mcp_secrets(frame.detail.trim(), &state.mcp_servers),
                )
            } else {
                let code = if conn_closed {
                    ErrorCode::AgentConnection
                } else {
                    ErrorCode::TurnFailed
                };
                let detail = redact_mcp_secrets(&err.to_string(), &state.mcp_servers);
                ErrorPayload::new(code, detail)
            };
            (false, false, Some(error), None)
        }
    };
    if ok && let Some(live) = state.conn.get().await {
        *live.pending_runtime_prompt.lock().await = None;
    }
    // 若本轮在 Ask 模式下批准过 `allow_always`，或轮中从 Auto 切回 Ask，必须在释放 turn_active 前关闭连接清除永久放行缓存。
    state.reset_allow_always_conn().await;
    let Some(cancelled) = state.flags.finish_turn(turn_gen) else {
        return;
    };
    let _ = state.events.send(DriverEvent::TurnFinished {
        ok: ok && !cancelled,
        interrupted: interrupted || cancelled,
        error: error.filter(|_| !cancelled),
        usage,
    });
}

async fn execute_turn(
    state: &Arc<AcpState>,
    input: &TurnInput,
    turn_gen: u64,
    cancel_grace: Duration,
) -> Result<(String, Option<TurnUsage>), ProviderError> {
    state.reset_allow_always_conn().await;
    let live = state.ensure_ready().await?;
    if state.flags.is_cancelled() {
        return Ok(("cancelled".into(), None));
    }
    state.sync_model(&live).await?;
    // 复用常驻连接开始新一轮前，先排空上一轮迟到或空闲期间的入站帧，防止串入本轮。
    live.rpc.flush_inbound().await?;
    live.rpc.begin_turn().await;
    if state.flags.is_cancelled() {
        return Ok(("cancelled".into(), None));
    }
    *state.active_prompt.lock().await = Some(ActivePrompt::new(
        Arc::clone(&live.rpc),
        live.session_id.clone(),
        state.events.clone(),
    ));

    let runtime_prompt = live.pending_runtime_prompt.lock().await.clone();
    if !state.flags.running(turn_gen) {
        return Ok(("cancelled".into(), None));
    }
    let prompt = live.rpc.call(
        "session/prompt",
        json!({
            "sessionId": live.session_id,
            "prompt": build_prompt_blocks_with_runtime(input, runtime_prompt.as_deref()),
        }),
        None,
    );
    tokio::pin!(prompt);
    // 正常推理不限时；仅打断后等待原生回包，超时关闭本次连接，由 run_turn 唯一收尾。
    let result = tokio::select! {
        result = &mut prompt => result,
        _ = state.flags.wait_cancelled(turn_gen) => {
            match tokio::time::timeout(cancel_grace, &mut prompt).await {
                Ok(result) => result,
                Err(_) => {
                    live.rpc.shutdown().await;
                    return Ok(("cancelled".into(), None));
                }
            }
        }
    };
    // 错误回包前的正文与工具终态也必须排空；栅栏错误不能覆盖原始 RPC 错误。
    if !live.rpc.is_closed() {
        let drained = live.rpc.flush_inbound().await;
        if result.is_ok() {
            drained?;
        }
    }
    let res = result?;
    let reason = res
        .get("stopReason")
        .and_then(Value::as_str)
        .unwrap_or("end_turn")
        .to_string();
    let usage = parse_prompt_usage(&res);
    Ok((reason, usage))
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
