//! ACP `DriverSession` 实现：后台预热、轮次执行、图片透传、交互审批回包与原生打断。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ErrorCode, ErrorPayload, PermissionMode, TurnUsage};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::debug;

use crate::acp::AcpAdapter;
use crate::acp::conn::{AcpState, DesiredModel};
use crate::acp::map::{build_prompt_blocks_with_runtime, parse_prompt_usage, permission_outcome};
use crate::acp::prompt::ActivePrompt;
use crate::process::redact_mcp_secrets;
use crate::traits::{
    DriverEvent, DriverProcessStatus, DriverSession, ProviderError, SessionLaunchSpec, TurnInput,
};

/// 对外暴露的 ACP 常驻会话句柄。
pub(crate) struct AcpSession<A: AcpAdapter> {
    state: Arc<AcpState<A>>,
}

impl<A: AcpAdapter> AcpSession<A> {
    pub(crate) fn open(
        adapter: Arc<A>,
        spec: SessionLaunchSpec,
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
        let system_prompt = spec
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let state = Arc::new(AcpState {
            adapter,
            scope: spec.scope,
            cwd: spec.cwd,
            mcp_servers: spec.mcp_servers,
            system_prompt,
            events,
            external_id: Mutex::new(external_id),
            desired_model: Mutex::new(DesiredModel {
                model: spec.model,
                effort: spec.effort,
                fast: spec.fast,
                thinking: spec.thinking,
                context_tier: spec.context_tier,
            }),
            known_models: Mutex::new(Vec::new()),
            permission: Mutex::new(spec.permission),
            conn: Mutex::new(None),
            ready_gate: Mutex::new(()),
            approvals: Mutex::new(HashMap::new()),
            turn_active: AtomicBool::new(false),
            active_prompt: Mutex::new(None),
            cancelled: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            used_allow_always: AtomicBool::new(false),
        });

        let warm = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(err) = warm.ensure_ready().await {
                debug!("ACP 后台预热未就绪，将在首轮发送时重试: {err}");
            }
        });

        Ok((Self { state }, rx))
    }
}

#[async_trait]
impl<A: AcpAdapter> DriverSession for AcpSession<A> {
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

        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            run_turn(state, input).await;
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
        let outcome = permission_outcome(
            decision,
            pending.allow_option_id.as_deref(),
            pending.deny_option_id.as_deref(),
        );
        pending.rpc.reply_ok(pending.rpc_id, outcome).await
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        if !self.state.turn_active.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.state.cancelled.store(true, Ordering::SeqCst);
        if let Some(prompt) = self.state.active_prompt.lock().await.as_mut() {
            prompt.discard_error_frame();
        }
        self.state.cancel_pending_approvals().await;
        let conn = self.state.conn.lock().await.clone();
        if let Some(live) = conn
            && !live.rpc.is_closed()
        {
            let children = live.rpc.turn_children().await;
            let _ = live
                .rpc
                .notify("session/cancel", json!({ "sessionId": live.session_id }))
                .await;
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
        if !self.state.turn_active.load(Ordering::SeqCst)
            && let Some(live) = self.state.conn.lock().await.clone()
            && !live.rpc.is_closed()
        {
            self.state.sync_model(&live).await?;
        }
        Ok(())
    }

    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError> {
        *self.state.permission.lock().await = permission;
        self.state.reset_if_ask_after_allow_always().await;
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
        let guard = self.state.conn.lock().await;
        match guard.as_ref() {
            Some(live) if !live.rpc.is_closed() => DriverProcessStatus {
                alive: true,
                pid: live.rpc.pid(),
            },
            _ => DriverProcessStatus {
                alive: false,
                pid: None,
            },
        }
    }

    async fn warm_up(&self) -> Result<(), ProviderError> {
        self.state.ensure_ready().await?;
        Ok(())
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        self.state.stopped.store(true, Ordering::SeqCst);
        self.state.cancelled.store(true, Ordering::SeqCst);
        self.state.active_prompt.lock().await.take();
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            self.state.cancel_pending_approvals(),
        )
        .await;
        let live = self.state.conn.lock().await.take();
        if let Some(live) = live {
            live.rpc.shutdown().await;
        }
        Ok(())
    }
}

async fn run_turn<A: AcpAdapter>(state: Arc<AcpState<A>>, input: TurnInput) {
    let outcome = execute_turn(&state, &input).await;
    let prompt = state.active_prompt.lock().await.take();
    state.cancel_pending_approvals().await;
    // 若轮次运行期间用户从 Auto 切回 Ask，必须在释放 turn_active 之前清掉曾放行 allow_always 的连接，防止与下一轮竞争。
    state.reset_if_ask_after_allow_always().await;

    let (ok, interrupted, error, usage) = match outcome {
        Ok((stop_reason, usage))
            if stop_reason == "cancelled" || state.cancelled.load(Ordering::SeqCst) =>
        {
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
        Err(_) if state.cancelled.load(Ordering::SeqCst) => (false, true, None, None),
        Err(err) => {
            let conn_closed = match prompt.as_ref() {
                Some(p) => p.connection_closed(),
                None => {
                    matches!(err, ProviderError::Process(_))
                        && state
                            .conn
                            .lock()
                            .await
                            .as_ref()
                            .is_none_or(|live| live.rpc.is_closed())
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
    if ok && let Some(live) = state.conn.lock().await.as_ref().cloned() {
        *live.pending_runtime_prompt.lock().await = None;
    }
    state.turn_active.store(false, Ordering::SeqCst);
    let _ = state.events.send(DriverEvent::TurnFinished {
        ok,
        interrupted,
        error,
        usage,
    });
}

async fn execute_turn<A: AcpAdapter>(
    state: &Arc<AcpState<A>>,
    input: &TurnInput,
) -> Result<(String, Option<TurnUsage>), ProviderError> {
    if *state.permission.lock().await == PermissionMode::Ask
        && state.used_allow_always.swap(false, Ordering::SeqCst)
        && let Some(old) = state.conn.lock().await.take()
    {
        old.rpc.shutdown().await;
    }
    let live = state.ensure_ready().await?;
    if state.cancelled.load(Ordering::SeqCst) {
        return Ok(("cancelled".into(), None));
    }
    state.sync_model(&live).await?;
    // 复用常驻连接开始新一轮前，先排空上一轮迟到或空闲期间的入站帧，防止串入本轮。
    live.rpc.flush_inbound().await?;
    live.rpc.begin_turn().await;
    if state.cancelled.load(Ordering::SeqCst) {
        return Ok(("cancelled".into(), None));
    }
    *state.active_prompt.lock().await = Some(ActivePrompt::new(
        Arc::clone(&live.rpc),
        live.session_id.clone(),
        state.events.clone(),
    ));

    let runtime_prompt = live.pending_runtime_prompt.lock().await.clone();
    let res = live
        .rpc
        .call(
            "session/prompt",
            json!({
                "sessionId": live.session_id,
                "prompt": build_prompt_blocks_with_runtime(input, runtime_prompt.as_deref()),
            }),
            None,
        )
        .await?;
    // 通过入站栅栏确保 session/prompt 回包前排队的尾帧 session/update 全部处理完毕，再判定本轮结果。
    live.rpc.flush_inbound().await?;
    let reason = res
        .get("stopReason")
        .and_then(Value::as_str)
        .unwrap_or("end_turn")
        .to_string();
    let usage = parse_prompt_usage(&res);
    Ok((reason, usage))
}
