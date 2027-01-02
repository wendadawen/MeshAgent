//! ACP `DriverSession` 实现：后台预热、轮次执行、图片透传、交互审批回包与原生打断。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, PermissionMode};
use serde_json::json;
use tokio::sync::{Mutex, Notify, mpsc, oneshot, watch};

use crate::acp::AcpAdapter;
use crate::acp::conn::{AcpState, DesiredModel, SteerPrompt, SteerSubmission, SyncOutcome};
use crate::acp::map::build_prompt_blocks;
use crate::acp::models::AcpModel;
use crate::acp::permission::{cancelled_outcome, permission_outcome};
use crate::acp::question_flow::{
    cancel_pending_questions, cancel_pending_questions_for_turn, respond_pending_question,
};
use crate::acp::turn_runner::{CANCEL_NOTIFY_TIMEOUT, run_turn};
use crate::session_kit::{
    ConnSlot, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags, spawn_warm_up, trim_non_empty,
};
use crate::traits::{
    DriverEvent, DriverProcessStatus, DriverSession, ProviderError, SessionLaunchSpec, TurnInput,
    report_steer,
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
        let (stopped_tx, _) = watch::channel(false);
        let initial_model = DesiredModel {
            model: spec.model,
            effort: trim_non_empty(spec.effort.as_deref()),
        };
        let state = Arc::new(AcpState {
            adapter,
            cached_models,
            cwd: spec.cwd,
            mcp_servers: spec.mcp_servers,
            system_prompt: trim_non_empty(spec.system_prompt.as_deref()),
            events,
            external_id: Mutex::new(trim_non_empty(spec.external_id.as_deref())),
            desired_model: Mutex::new(initial_model.clone()),
            model_seq: AtomicU64::new(0),
            desired_model_seq: AtomicU64::new(0),
            known_models: Mutex::new(Vec::new()),
            last_parameterized: Mutex::new(None),
            probed_legacy_catalog: AtomicBool::new(false),
            permission: Mutex::new(spec.permission),
            conn: ConnSlot::default(),
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            questions: PendingMap::default(),
            permission_reply_gate: Mutex::new(()),
            permission_reply_seq: AtomicU64::new(0),
            permission_settled: Arc::new(Notify::new()),
            flags: TurnFlags::default(),
            stopped_tx,
            warm_task: std::sync::Mutex::new(None),
            active_prompt: Mutex::new(None),
            active_steer: Mutex::new(None),
        });

        let warm_abort = spawn_warm_up(
            &state,
            "ACP",
            |s| s.flags.is_stopped(),
            |s| &s.mcp_servers,
            move |warm| async move { warm.ensure_ready_for(&initial_model).await.map(|_| ()) },
        );
        *state
            .warm_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(warm_abort);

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
        let (turn_gen, desired) = {
            let model = self.state.desired_model.lock().await;
            let version = self.state.model_seq.load(Ordering::SeqCst);
            (self.state.flags.try_begin_turn()?, (version, model.clone()))
        };
        let cancel_grace = self.cancel_grace;
        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            run_turn(state, input, turn_gen, cancel_grace, desired).await;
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
        // 等在途自动审批回包先落盘再校验审批/提问队列；挂起交互期间不发原生插话，回落正常排队。
        drop(self.state.permission_reply_gate.lock().await);
        if !self.state.approvals.is_empty().await || !self.state.questions.is_empty().await {
            return Err(ProviderError::Unsupported(
                "当前轮次正在等待审批或提问回答，请排队发送".into(),
            ));
        }
        let seq_before = self.state.permission_reply_seq.load(Ordering::Acquire);
        let prompt = SteerPrompt {
            blocks: build_prompt_blocks(input),
            delivery_id: input.delivery_id.clone(),
        };
        let (turn_gen, rpc, session_id, done_tx) = {
            let mut guard = self.state.active_steer.lock().await;
            let Some(handle) = guard.as_mut() else {
                return Err(ProviderError::Unsupported("当前轮次不接收原生插话".into()));
            };
            if !self.state.flags.running(handle.turn_gen) {
                return Err(ProviderError::Unsupported("当前轮次已打断或结束".into()));
            }
            if !Arc::ptr_eq(&handle.rpc, &live.rpc) || handle.rpc.is_closed() {
                return Err(ProviderError::Unsupported("当前 ACP 连接已变更".into()));
            }
            if let Some(queue) = handle.following.as_mut() {
                report_steer(&self.state.events, prompt.delivery_id.as_ref(), true);
                queue.push_back(prompt);
                return Ok(());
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
            handle.following = Some(Default::default());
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
                json!({ "sessionId": session_id, "prompt": prompt.blocks }),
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
        if done_tx
            .send(Some(SteerSubmission {
                prompt,
                seq_before,
                waiter,
            }))
            .is_err()
        {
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
        let _gate = self.state.permission_reply_gate.lock().await;
        let pending = self
            .state
            .approvals
            .take(approval_id, "未找到待处理的审批请求")
            .await?;
        let still_active = self.state.flags.is_active_uncancelled()
            && pending.turn_gen.is_none_or(|g| self.state.flags.running(g));
        if !still_active {
            // 并发 interrupt/stop 后严禁向子进程下发 allow-once，回发取消态防止挂起。
            let _ = pending
                .rpc
                .reply_ok(pending.rpc_id, cancelled_outcome())
                .await;
            return Err(ProviderError::Process(
                "当前轮次已打断或结束，已拒绝审批回包".into(),
            ));
        }
        if let Some((id, patch)) = pending.preview
            && let Some(prompt) = self
                .state
                .active_prompt
                .lock()
                .await
                .as_mut()
                .filter(|p| p.owns_connection(&pending.rpc))
        {
            prompt.approval_preview(
                id,
                (decision == ApprovalDecision::Allow && pending.allow_option_id.is_some())
                    .then_some(patch),
            );
        }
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
        self.state.mark_interaction_replied();
        Ok(())
    }

    async fn respond_question(
        &self,
        question_id: &str,
        answer: &[mesh_protocol::QuestionAnswer],
    ) -> Result<(), ProviderError> {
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
        {
            let mut steer = self.state.active_steer.lock().await;
            if steer.as_ref().is_some_and(|h| h.turn_gen == turn_gen) {
                steer.take();
            }
        }
        let _ = tokio::time::timeout(STOP_DRAIN_TIMEOUT, async {
            self.state.cancel_pending_approvals_for_turn(turn_gen).await;
            cancel_pending_questions_for_turn(&self.state, turn_gen).await;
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
        fast: bool,
        thinking: bool,
        context_tier: Option<&str>,
    ) -> Result<(), ProviderError> {
        if fast {
            return Err(ProviderError::InvalidInput("ACP 不支持 fast 模式".into()));
        }
        if thinking {
            return Err(ProviderError::InvalidInput(
                "ACP 不支持显式 thinking 开关".into(),
            ));
        }
        if let Some(tier) = context_tier.map(str::trim).filter(|s| !s.is_empty()) {
            return Err(ProviderError::InvalidInput(format!(
                "ACP 不支持自定义 context_tier 参数值: {tier}"
            )));
        }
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
        self.state.abort_warm_task();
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

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
