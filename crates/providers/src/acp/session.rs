//! ACP `DriverSession` 实现：后台预热、轮次执行、图片透传、交互审批回包与原生打断。

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ErrorCode, PermissionMode, TurnUsage};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};
use tracing::debug;

use crate::acp::AcpAdapter;
use crate::acp::conn::{AcpState, DesiredModel, SteerHandle};
use crate::acp::map::{build_prompt_blocks, parse_prompt_usage, permission_outcome};
use crate::acp::models::AcpModel;
use crate::acp::prompt::ActivePrompt;
use crate::acp::question_flow::{cancel_pending_questions, respond_pending_question};
use crate::session_kit::{
    ConnSlot, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags, redacted_error, trim_non_empty,
};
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
            questions: PendingMap::default(),
            flags: TurnFlags::default(),
            active_prompt: Mutex::new(None),
            active_steer: Mutex::new(None),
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

    #[cfg(test)]
    pub(super) fn from_state_for_test(state: Arc<AcpState>) -> Self {
        Self {
            state,
            cancel_grace: Duration::from_secs(5),
        }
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

    async fn steer(&self, input: &TurnInput) -> Result<(), ProviderError> {
        let Some(live) = self.state.conn.get_alive().await else {
            return Err(ProviderError::Unsupported("尚无存活的 ACP 会话连接".into()));
        };
        if !live.native_steer {
            return Err(ProviderError::Unsupported(
                "当前 ACP 服务端不支持原生插话".into(),
            ));
        }
        if !self.state.flags.is_active_uncancelled() {
            return Err(ProviderError::Unsupported(
                "当前没有进行中的轮次可供插话".into(),
            ));
        }
        let guard = self.state.active_steer.lock().await;
        let Some(handle) = guard.as_ref() else {
            return Err(ProviderError::Unsupported("当前轮次不接收原生插话".into()));
        };
        if !Arc::ptr_eq(&handle.rpc, &live.rpc) || handle.rpc.is_closed() {
            return Err(ProviderError::Unsupported("当前 ACP 连接已变更".into()));
        }
        let (done_tx, done_rx) = oneshot::channel();
        // 先注册等待接收端再发 RPC，确保当前 prompt 因插话提前收尾时不会丢失后续回包。
        if handle.tx.send(done_rx).is_err() {
            return Err(ProviderError::Unsupported("当前轮次已结束".into()));
        }
        let rpc = Arc::clone(&handle.rpc);
        let session_id = handle.session_id.clone();
        let blocks = build_prompt_blocks(input);
        drop(guard);
        tokio::spawn(async move {
            let res = rpc
                .call(
                    "session/prompt",
                    json!({ "sessionId": session_id, "prompt": blocks }),
                    None,
                )
                .await;
            let _ = done_tx.send(res);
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
        let outcome = permission_outcome(
            decision,
            pending.allow_option_id.as_deref(),
            pending.deny_option_id.as_deref(),
        );
        pending.rpc.reply_ok(pending.rpc_id, outcome).await?;
        if decision == ApprovalDecision::Allow
            && pending.allow_is_always
            && let Some(live) = self.state.conn.get().await
            && Arc::ptr_eq(&live.rpc, &pending.rpc)
        {
            live.used_allow_always.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    async fn respond_question(&self, question_id: &str, answer: &str) -> Result<(), ProviderError> {
        respond_pending_question(&self.state, question_id, answer).await
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        let Some(turn_gen) = self.state.flags.mark_cancelled() else {
            return Ok(());
        };
        {
            let _active = self.state.active_prompt.lock().await;
            if self.state.flags.current() != Some(turn_gen) {
                return Ok(());
            }
        }
        self.state.cancel_pending_approvals().await;
        cancel_pending_questions(&self.state).await;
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
        let next = DesiredModel {
            model: model.to_string(),
            effort: effort.map(str::to_string),
            fast,
            thinking,
            context_tier: context_tier.map(str::to_string),
        };
        let mut desired = self.state.desired_model.lock().await;
        if !self.state.flags.is_active()
            && let Some(live) = self.state.conn.get_alive().await
        {
            // 先完成远端模型确认，成功后再提交本地目标，避免单次切模型失败毒化后续全部轮次。
            self.state.sync_model_to(&live, &next).await?;
        }
        *desired = next;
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
        self.state.active_steer.lock().await.take();
        self.state.active_prompt.lock().await.take();
        let _ =
            tokio::time::timeout(STOP_DRAIN_TIMEOUT, self.state.cancel_pending_approvals()).await;
        let _ =
            tokio::time::timeout(STOP_DRAIN_TIMEOUT, cancel_pending_questions(&self.state)).await;
        self.state.conn.shutdown().await;
        Ok(())
    }
}

async fn run_turn(state: Arc<AcpState>, input: TurnInput, turn_gen: u64, cancel_grace: Duration) {
    let outcome = execute_turn(&state, &input, turn_gen, cancel_grace).await;
    state.active_steer.lock().await.take();
    let prompt = state.active_prompt.lock().await.take();
    state.cancel_pending_approvals().await;
    cancel_pending_questions(&state).await;

    let (ok, interrupted, error, usage) = match outcome {
        Ok((stop_reason, usage)) if stop_reason == "cancelled" || state.flags.is_cancelled() => {
            (false, true, None, usage)
        }
        Ok((_, usage)) => {
            if let Some(p) = prompt {
                p.finish();
            }
            (true, false, None, usage)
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
            let code = if conn_closed {
                ErrorCode::AgentConnection
            } else {
                ErrorCode::TurnFailed
            };
            let error = redacted_error(code, &err.to_string(), &state.mcp_servers);
            (false, false, Some(error), None)
        }
    };
    // 若本轮在 Ask 模式下批准过 `allow_always`，或轮中从 Auto 切回 Ask，必须在释放 turn_active 前关闭连接清除永久放行缓存。
    state.reset_allow_always_conn().await;
    state.finish_turn(turn_gen, ok, interrupted, error, usage);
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

    if !state.flags.running(turn_gen) {
        return Ok(("cancelled".into(), None));
    }
    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel();
    if live.native_steer {
        *state.active_steer.lock().await = Some(SteerHandle {
            rpc: Arc::clone(&live.rpc),
            session_id: live.session_id.clone(),
            tx: steer_tx,
        });
    }
    let (first_tx, first_rx) = oneshot::channel();
    {
        let rpc = Arc::clone(&live.rpc);
        let session_id = live.session_id.clone();
        let blocks = build_prompt_blocks(input);
        tokio::spawn(async move {
            let res = rpc
                .call(
                    "session/prompt",
                    json!({ "sessionId": session_id, "prompt": blocks }),
                    None,
                )
                .await;
            let _ = first_tx.send(res);
        });
    }
    let mut current_rx = first_rx;
    let (reason, usage) = loop {
        // 正常推理不限时；仅打断后等待原生回包，超时关闭本次连接，由 run_turn 唯一收尾。
        let result = tokio::select! {
            recv = &mut current_rx => recv.unwrap_or_else(|_| Err(ProviderError::Process("ACP 推理任务意外终止".into()))),
            _ = state.flags.wait_cancelled(turn_gen) => {
                state.active_steer.lock().await.take();
                match tokio::time::timeout(cancel_grace, &mut current_rx).await {
                    Ok(recv) => recv.unwrap_or_else(|_| Ok(json!({ "stopReason": "cancelled" }))),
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
        let res = match result {
            Ok(v) => v,
            Err(err) => {
                state.active_steer.lock().await.take();
                return Err(err);
            }
        };
        // 持锁检查是否存在原生插话续接 prompt：无则清空句柄收尾，有则继续等待被插话后的新 prompt 回包。
        let next_rx = {
            let mut guard = state.active_steer.lock().await;
            match steer_rx.try_recv() {
                Ok(rx) => Some(rx),
                Err(_) => {
                    *guard = None;
                    None
                }
            }
        };
        if let Some(rx) = next_rx {
            current_rx = rx;
            continue;
        }
        let reason = res
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
            .to_string();
        let usage = parse_prompt_usage(&res);
        break (reason, usage);
    };
    Ok((reason, usage))
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
