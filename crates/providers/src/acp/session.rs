//! ACP `DriverSession` 实现：后台预热、轮次执行、图片透传、交互审批回包与原生打断。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ErrorCode, PermissionMode, TurnUsage};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tracing::debug;

use crate::acp::AcpAdapter;
use crate::acp::conn::{AcpState, DesiredModel, LiveConn, SteerHandle, SyncOutcome};
use crate::acp::map::{build_prompt_blocks, parse_prompt_usage, stop_reason_error};
use crate::acp::models::AcpModel;
use crate::acp::permission::permission_outcome;
use crate::acp::prompt::ActivePrompt;
use crate::acp::question_flow::{cancel_pending_questions, respond_pending_question};
use crate::acp::turn_drain::{SteerNext, cancel_and_drain, merge_turn_usage, next_steered_waiter};
use crate::redact::redact_mcp_secrets;
use crate::session_kit::{
    ConnSlot, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags, classify_driver_error, redacted_error,
    trim_non_empty,
};
use crate::stdio::jsonrpc::RpcFailure;
use crate::traits::{
    DriverEvent, DriverProcessStatus, DriverSession, ProviderError, SessionLaunchSpec, TurnInput,
};

const CANCEL_NOTIFY_TIMEOUT: Duration = Duration::from_millis(1500);

enum AcpTurnError {
    Driver(ProviderError),
    RemoteRpc(ProviderError),
}

impl From<ProviderError> for AcpTurnError {
    fn from(err: ProviderError) -> Self {
        Self::Driver(err)
    }
}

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
        let (stopped_tx, _) = watch::channel(false);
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
            model_seq: AtomicU64::new(0),
            desired_model_seq: AtomicU64::new(0),
            known_models: Mutex::new(Vec::new()),
            probed_legacy_catalog: AtomicBool::new(false),
            permission: Mutex::new(spec.permission),
            conn: ConnSlot::default(),
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            questions: PendingMap::default(),
            flags: TurnFlags::default(),
            stopped_tx,
            session_owners: AtomicUsize::new(1),
            active_prompt: Mutex::new(None),
            active_steer: Mutex::new(None),
        });

        let warm = Arc::downgrade(&state);
        tokio::spawn(async move {
            let Some(warm) = warm.upgrade() else {
                return;
            };
            if warm.flags.is_stopped() {
                return;
            }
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
        state.session_owners.fetch_add(1, Ordering::SeqCst);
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
                let _ = tokio::time::timeout(
                    CANCEL_NOTIFY_TIMEOUT,
                    rpc.notify("session/cancel", json!({ "sessionId": session_id })),
                )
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
        // 在回包写入管道前先置位，避免 CLI 极速结束本轮时竞态漏检 `used_allow_always`。
        if decision == ApprovalDecision::Allow
            && pending.allow_is_always
            && let Some(live) = self.state.conn.get().await
            && Arc::ptr_eq(&live.rpc, &pending.rpc)
        {
            live.used_allow_always.store(true, Ordering::SeqCst);
        }
        pending.rpc.reply_ok(pending.rpc_id, outcome).await?;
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
        let _ = tokio::time::timeout(STOP_DRAIN_TIMEOUT, async {
            self.state.cancel_pending_approvals(None).await;
            cancel_pending_questions(&self.state, None).await;
        })
        .await;
        if let Some(live) = self
            .state
            .conn
            .get_alive_for_turn(&self.state.flags, turn_gen)
            .await
        {
            let children = live.rpc.turn_children().await;
            if self.state.flags.current() == Some(turn_gen) {
                let _ = tokio::time::timeout(
                    CANCEL_NOTIFY_TIMEOUT,
                    live.rpc
                        .notify("session/cancel", json!({ "sessionId": live.session_id })),
                )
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
        let my_seq = self.state.model_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let next = DesiredModel {
            model: model.to_string(),
            effort: trim_non_empty(effort),
        };
        // 活跃轮次（含冷启动握手期）仅更新内存目标，绝不争抢 `ready_gate` 阻塞等待连接初始化。
        if self.state.flags.is_active() {
            self.state.commit_desired_model(my_seq, next).await;
            return Ok(());
        }
        // 用 `ready_gate` 与 `ensure_ready` 串行化，绝不持 `desired_model` 锁跨越远端 RPC。
        let _ready = self.state.ready_gate.lock().await;
        if my_seq < self.state.desired_model_seq.load(Ordering::SeqCst) {
            return Ok(());
        }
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
        self.state.commit_desired_model(my_seq, next).await;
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
        let _ = self.state.stopped_tx.send(true);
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

impl Drop for AcpSession {
    fn drop(&mut self) {
        self.state.on_session_drop();
    }
}

async fn run_turn(state: Arc<AcpState>, input: TurnInput, turn_gen: u64, cancel_grace: Duration) {
    let outcome = execute_turn(&state, &input, turn_gen, cancel_grace).await;
    state.active_steer.lock().await.take();
    let prompt = state.active_prompt.lock().await.take();
    let _ = tokio::time::timeout(STOP_DRAIN_TIMEOUT, async {
        state.cancel_pending_approvals(None).await;
        cancel_pending_questions(&state, None).await;
    })
    .await;

    let cancelled = state.flags.was_cancelled(turn_gen);
    let (ok, interrupted, error, usage) = match outcome {
        Ok((stop_reason, usage)) if stop_reason == "cancelled" || cancelled => {
            (false, true, None, usage)
        }
        Ok((stop_reason, usage)) => match stop_reason_error(&stop_reason) {
            Some(err) => (false, false, Some(err), usage),
            None => {
                if let Some(p) = prompt {
                    p.finish();
                }
                (true, false, None, usage)
            }
        },
        Err(_) if cancelled => (false, true, None, None),
        Err(AcpTurnError::RemoteRpc(err)) => {
            let error = redacted_error(ErrorCode::TurnFailed, &err.to_string(), &state.mcp_servers);
            (false, false, Some(error), None)
        }
        Err(AcpTurnError::Driver(err)) => {
            let conn_closed = match prompt.as_ref() {
                Some(p) => p.connection_closed(),
                None => {
                    matches!(err, ProviderError::Process(_))
                        && state.conn.get_alive().await.is_none()
                }
            };
            let stderr = match prompt.as_ref() {
                Some(p) if conn_closed => p.stderr_snapshot().await,
                _ => String::new(),
            };
            let error = classify_driver_error(
                &err,
                conn_closed,
                &stderr,
                ErrorCode::TurnFailed,
                &state.mcp_servers,
            );
            (false, false, Some(error), None)
        }
    };
    // 若本轮在 Ask 模式下批准过 `allow_always`，或轮中从 Auto 切回 Ask，必须在释放 turn_active 前关闭连接清除永久放行缓存。
    state.reset_allow_always_conn().await;
    state.finish_turn(turn_gen, ok, interrupted, error, usage);
}

async fn prepare_live_for_turn(
    state: &Arc<AcpState>,
    turn_gen: u64,
) -> Result<Option<Arc<LiveConn>>, ProviderError> {
    state.reset_allow_always_conn().await;
    if !state.flags.running(turn_gen) {
        return Ok(None);
    }
    let mut live = state.ensure_ready().await?;
    if !state.flags.running(turn_gen) {
        return Ok(None);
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
        if !state.flags.running(turn_gen) {
            return Ok(None);
        }
    }
    // 复用常驻连接开始新一轮前，先排空上一轮迟到或空闲期间的入站帧，防止串入本轮。
    live.rpc.flush_inbound().await?;
    live.rpc.begin_turn().await;
    if state
        .conn
        .bind_turn(&live, &state.flags, turn_gen)
        .await
        .is_none()
    {
        if !state.flags.running(turn_gen) {
            return Ok(None);
        }
        return Err(ProviderError::Process("底层常驻进程意外退出".into()));
    }
    Ok(Some(live))
}

async fn execute_turn(
    state: &Arc<AcpState>,
    input: &TurnInput,
    turn_gen: u64,
    cancel_grace: Duration,
) -> Result<(String, Option<TurnUsage>), AcpTurnError> {
    let live = tokio::select! {
        biased;
        _ = state.flags.wait_cancelled(turn_gen) => {
            return Ok(("cancelled".into(), None));
        }
        res = prepare_live_for_turn(state, turn_gen) => match res? {
            Some(live) => live,
            None => return Ok(("cancelled".into(), None)),
        },
    };
    *state.active_prompt.lock().await = Some(ActivePrompt::new(
        Arc::clone(&live.rpc),
        live.session_id.clone(),
        state.events.clone(),
    ));
    let blocks = build_prompt_blocks(input);
    if !state.flags.running(turn_gen) {
        return Ok(("cancelled".into(), None));
    }
    let mut current_waiter = live
        .rpc
        .start_call(
            "session/prompt",
            json!({ "sessionId": live.session_id, "prompt": blocks }),
        )
        .await?;
    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel();
    if live.native_steer {
        let mut guard = state.active_steer.lock().await;
        if state.flags.running(turn_gen) {
            *guard = Some(SteerHandle {
                turn_gen,
                rpc: Arc::clone(&live.rpc),
                session_id: live.session_id.clone(),
                tx: steer_tx,
            });
        }
    }
    if !state.flags.running(turn_gen) && !state.flags.is_stopped() && !live.rpc.is_closed() {
        let _ = tokio::time::timeout(
            CANCEL_NOTIFY_TIMEOUT,
            live.rpc
                .notify("session/cancel", json!({ "sessionId": live.session_id })),
        )
        .await;
    }
    let mut total_usage: Option<TurnUsage> = None;
    let (reason, usage) = loop {
        // 正常推理不限时；仅打断后等待全部在途 prompt（含已派发插话）在 cancel_grace 内收敛，超时断连重建。
        let mut wait_fut = std::pin::pin!(current_waiter.wait());
        let result = tokio::select! {
            biased;
            _ = state.flags.wait_cancelled(turn_gen) => {
                cancel_and_drain(
                    state,
                    &live.rpc,
                    cancel_grace,
                    async { (&mut wait_fut).await.ok() },
                    &mut steer_rx,
                    &mut total_usage,
                )
                .await;
                return Ok(("cancelled".into(), total_usage));
            }
            res = &mut wait_fut => res,
        };
        // 无论管道是否刚 EOF，必须先排空已入队的尾部通知，杜绝最后一段回复被吞。
        let drained = live.rpc.drain_inbound_on_turn_end().await;
        if result.is_ok() {
            drained?;
        }
        let res = match result {
            Ok(v) => v,
            Err(failure) => {
                state.active_steer.lock().await.take();
                // 若已有并发插话被派发到同一连接，断连重建避免悬挂 prompt 污染下一轮。
                if steer_rx.try_recv().is_ok() {
                    live.rpc.shutdown().await;
                }
                return Err(match failure {
                    RpcFailure::Remote(err) => AcpTurnError::RemoteRpc(err),
                    RpcFailure::Local(err) => AcpTurnError::Driver(err),
                });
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

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
