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
use crate::acp::conn::{AcpState, DesiredModel, SteerHandle, SyncOutcome};
use crate::acp::map::{build_prompt_blocks, parse_prompt_usage, permission_outcome};
use crate::acp::models::AcpModel;
use crate::acp::prompt::ActivePrompt;
use crate::acp::question_flow::{cancel_pending_questions, respond_pending_question};
use crate::process::redact_mcp_secrets;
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
                effort: trim_non_empty(spec.effort.as_deref()),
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
                debug!(
                    "ACP 后台预热未就绪，将在首轮发送时重试: {}",
                    redact_mcp_secrets(&err.to_string(), &warm.mcp_servers)
                );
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

    #[cfg(test)]
    pub(super) fn set_cancel_grace_for_test(&mut self, grace: Duration) {
        self.cancel_grace = grace;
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
        let blocks = build_prompt_blocks(input);
        let (turn_gen, rpc, session_id, done_tx) = {
            let guard = self.state.active_steer.lock().await;
            let Some(handle) = guard.as_ref() else {
                return Err(ProviderError::Unsupported("当前轮次不接收原生插话".into()));
            };
            if !self.state.flags.running(handle.turn_gen) {
                return Err(ProviderError::Unsupported("当前轮次已打断或结束".into()));
            }
            if !Arc::ptr_eq(&handle.rpc, &live.rpc) || handle.rpc.is_closed() {
                return Err(ProviderError::Unsupported("当前 ACP 连接已变更".into()));
            }
            let (done_tx, done_rx) = oneshot::channel();
            // 锁内仅登记等待槽并克隆句柄，立即释放 `active_steer` 再做 stdin 写 I/O，避免阻塞 interrupt/stop。
            if handle.tx.send(done_rx).is_err() {
                return Err(ProviderError::Unsupported("当前轮次已结束".into()));
            }
            if !self.state.flags.running(handle.turn_gen) || done_tx.is_closed() {
                let _ = done_tx.send(None);
                return Err(ProviderError::Unsupported("当前轮次已打断或结束".into()));
            }
            (
                handle.turn_gen,
                Arc::clone(&handle.rpc),
                handle.session_id.clone(),
                done_tx,
            )
        };
        let waiter = match rpc
            .start_call(
                "session/prompt",
                json!({ "sessionId": session_id, "prompt": blocks }),
            )
            .await
        {
            Ok(waiter) => waiter,
            Err(err) => {
                let _ = done_tx.send(None);
                return Err(err);
            }
        };
        // 若写帧期间并发发生 interrupt/stop，先发出的取消可能早于本条 prompt，必须立即补发取消或关停。
        if !self.state.flags.running(turn_gen) {
            if self.state.flags.is_stopped() {
                rpc.shutdown().await;
            } else if !rpc.is_closed() {
                let _ = rpc
                    .notify("session/cancel", json!({ "sessionId": session_id }))
                    .await;
            }
        }
        if done_tx.send(Some(waiter)).is_err() {
            rpc.shutdown().await;
            return Err(ProviderError::Process(
                "ACP 原生插话发送后主轮已退出，已关闭连接防止串轮".into(),
            ));
        }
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
        self.state.active_steer.lock().await.take();
        self.state.cancel_pending_approvals(None).await;
        cancel_pending_questions(&self.state, None).await;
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
            // 本轮 ReapScope::Turn 快照仅含本轮已验证 Identity，快返 cancelled 时也必须无条件回收。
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
        _context_tier: Option<&str>,
    ) -> Result<(), ProviderError> {
        let next = DesiredModel {
            model: model.to_string(),
            effort: trim_non_empty(effort),
        };
        // 用 `ready_gate` 与 `ensure_ready` 串行化，绝不持 `desired_model` 锁跨越远端 RPC。
        let _ready = self.state.ready_gate.lock().await;
        if !self.state.flags.is_active()
            && let Some(live) = self.state.conn.get_alive().await
            && matches!(
                self.state.sync_model_to(&live, &next).await?,
                SyncOutcome::NeedsReconnect
            )
        {
            self.state
                .conn
                .detach_if_and_shutdown(
                    |cur| Arc::ptr_eq(cur, &live),
                    &self.state.events,
                    &self.state.flags,
                )
                .await;
        }
        *self.state.desired_model.lock().await = next;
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
        // 先关闭底层连接立即唤醒 `shutdown_tx` 中止在途阻塞写帧，再清理待决状态。
        self.state.conn.shutdown().await;
        self.state.active_steer.lock().await.take();
        self.state.active_prompt.lock().await.take();
        let _ = tokio::time::timeout(STOP_DRAIN_TIMEOUT, async {
            self.state.cancel_pending_approvals(None).await;
            cancel_pending_questions(&self.state, None).await;
        })
        .await;
        Ok(())
    }
}

async fn run_turn(state: Arc<AcpState>, input: TurnInput, turn_gen: u64, cancel_grace: Duration) {
    let outcome = execute_turn(&state, &input, turn_gen, cancel_grace).await;
    state.active_steer.lock().await.take();
    let prompt = state.active_prompt.lock().await.take();
    state.cancel_pending_approvals(None).await;
    cancel_pending_questions(&state, None).await;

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
    let mut live = state.ensure_ready().await?;
    if state.flags.is_cancelled() {
        return Ok(("cancelled".into(), None));
    }
    if matches!(state.sync_model(&live).await?, SyncOutcome::NeedsReconnect) {
        {
            let _ready = state.ready_gate.lock().await;
            state
                .conn
                .detach_if_and_shutdown(|cur| Arc::ptr_eq(cur, &live), &state.events, &state.flags)
                .await;
        }
        live = state.ensure_ready().await?;
        if state.flags.is_cancelled() {
            return Ok(("cancelled".into(), None));
        }
    }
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
            turn_gen,
            rpc: Arc::clone(&live.rpc),
            session_id: live.session_id.clone(),
            tx: steer_tx,
        });
    }
    let blocks = build_prompt_blocks(input);
    let mut current_waiter = live
        .rpc
        .start_call(
            "session/prompt",
            json!({ "sessionId": live.session_id, "prompt": blocks }),
        )
        .await?;
    let mut total_usage: Option<TurnUsage> = None;
    let (reason, usage) = loop {
        // 正常推理不限时；仅打断后等待全部在途 prompt（含已派发插话）在 cancel_grace 内收敛，超时断连重建。
        let mut wait_fut = std::pin::pin!(current_waiter.wait());
        let result = tokio::select! {
            res = &mut wait_fut => res.map_err(ProviderError::from),
            _ = state.flags.wait_cancelled(turn_gen) => {
                state.active_steer.lock().await.take();
                let deadline = tokio::time::Instant::now() + cancel_grace;
                let Ok(first_res) = tokio::time::timeout_at(deadline, &mut wait_fut).await else {
                    live.rpc.shutdown().await;
                    return Ok(("cancelled".into(), total_usage));
                };
                if let Ok(val) = first_res {
                    merge_turn_usage(&mut total_usage, parse_prompt_usage(&val));
                }
                if !drain_steered_prompts(&mut steer_rx, deadline, &mut total_usage).await {
                    live.rpc.shutdown().await;
                    return Ok(("cancelled".into(), total_usage));
                }
                if !live.rpc.is_closed() {
                    let _ = live.rpc.flush_inbound().await;
                }
                return Ok(("cancelled".into(), total_usage));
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
                // 若已有并发插话被派发到同一连接，断连重建避免悬挂 prompt 污染下一轮。
                if steer_rx.try_recv().is_ok() {
                    live.rpc.shutdown().await;
                }
                return Err(err);
            }
        };
        merge_turn_usage(&mut total_usage, parse_prompt_usage(&res));
        // 锁内只摘队列项，锁外等待写帧结果并响应取消/超时。
        match next_steered_waiter(
            state,
            &live.rpc,
            turn_gen,
            cancel_grace,
            &mut steer_rx,
            &mut total_usage,
        )
        .await
        {
            SteerNext::Waiter(waiter) => {
                current_waiter = waiter;
                continue;
            }
            SteerNext::Cancelled => return Ok(("cancelled".into(), total_usage)),
            SteerNext::None => {}
        }
        let reason = res
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
            .to_string();
        break (reason, total_usage);
    };
    Ok((reason, usage))
}

fn merge_turn_usage(acc: &mut Option<TurnUsage>, next: Option<TurnUsage>) {
    let Some(next) = next else {
        return;
    };
    match acc {
        Some(total) => {
            total.input_tokens = total.input_tokens.saturating_add(next.input_tokens);
            total.output_tokens = total.output_tokens.saturating_add(next.output_tokens);
            total.total_tokens = total.total_tokens.saturating_add(next.total_tokens);
            total.cache_read_tokens = total
                .cache_read_tokens
                .saturating_add(next.cache_read_tokens);
            total.cache_creation_tokens = total
                .cache_creation_tokens
                .saturating_add(next.cache_creation_tokens);
            if let Some(more) = next.inferences {
                let list = total.inferences.get_or_insert_with(Vec::new);
                let remain = 64usize.saturating_sub(list.len());
                list.extend(more.into_iter().take(remain));
            }
        }
        None => *acc = Some(next),
    }
}

enum SteerNext {
    Waiter(crate::stdio::jsonrpc::RpcResponseWaiter),
    None,
    Cancelled,
}

async fn next_steered_waiter(
    state: &AcpState,
    rpc: &crate::stdio::jsonrpc::JsonRpcClient,
    turn_gen: u64,
    cancel_grace: Duration,
    steer_rx: &mut mpsc::UnboundedReceiver<
        oneshot::Receiver<Option<crate::stdio::jsonrpc::RpcResponseWaiter>>,
    >,
    total_usage: &mut Option<TurnUsage>,
) -> SteerNext {
    loop {
        let pending_rx = {
            let mut guard = state.active_steer.lock().await;
            match steer_rx.try_recv() {
                Ok(rx) => Some(rx),
                Err(_) => {
                    *guard = None;
                    None
                }
            }
        };
        let Some(mut rx) = pending_rx else {
            return SteerNext::None;
        };
        tokio::select! {
            res = &mut rx => {
                if let Ok(Some(waiter)) = res {
                    return SteerNext::Waiter(waiter);
                }
            }
            _ = state.flags.wait_cancelled(turn_gen) => {
                state.active_steer.lock().await.take();
                let deadline = tokio::time::Instant::now() + cancel_grace;
                let Ok(ready) = tokio::time::timeout_at(deadline, &mut rx).await else {
                    rpc.shutdown().await;
                    return SteerNext::Cancelled;
                };
                if let Ok(Some(waiter)) = ready {
                    let Ok(res) = tokio::time::timeout_at(deadline, waiter.wait()).await else {
                        rpc.shutdown().await;
                        return SteerNext::Cancelled;
                    };
                    if let Ok(val) = res {
                        merge_turn_usage(total_usage, parse_prompt_usage(&val));
                    }
                }
                if !drain_steered_prompts(steer_rx, deadline, total_usage).await {
                    rpc.shutdown().await;
                    return SteerNext::Cancelled;
                }
                if !rpc.is_closed() {
                    let _ = rpc.flush_inbound().await;
                }
                return SteerNext::Cancelled;
            }
        }
    }
}

/// 打断宽限期内回收所有已派发的插话 `session/prompt`，全部收敛返回 `true`，任意超时返回 `false`。
async fn drain_steered_prompts(
    steer_rx: &mut mpsc::UnboundedReceiver<
        oneshot::Receiver<Option<crate::stdio::jsonrpc::RpcResponseWaiter>>,
    >,
    deadline: tokio::time::Instant,
    total_usage: &mut Option<TurnUsage>,
) -> bool {
    while let Ok(ready_rx) = steer_rx.try_recv() {
        let Ok(ready) = tokio::time::timeout_at(deadline, ready_rx).await else {
            return false;
        };
        let Ok(Some(waiter)) = ready else {
            continue;
        };
        let Ok(res) = tokio::time::timeout_at(deadline, waiter.wait()).await else {
            return false;
        };
        if let Ok(val) = res {
            merge_turn_usage(total_usage, parse_prompt_usage(&val));
        }
    }
    true
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
