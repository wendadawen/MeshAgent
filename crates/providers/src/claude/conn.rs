//! Claude Code 常驻进程连接管理、参数拼装与在线模型同步。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex as SyncMutex, Weak};

use mesh_protocol::{ApprovalDecision, ErrorPayload, ExternalMcpServer, PermissionMode, TurnUsage};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, mpsc, oneshot, watch};

use crate::claude::control::{
    CONTROL_ERROR_PREFIX, ClaudeLaunchArgs, build_claude_args_with_options,
    build_permission_response, encode_mcp_config, resume_session_missing,
};
pub(super) use crate::claude::dynamic::{AppliedEffort, ClaudeModelState, ReconcileOutcome};
use crate::claude::dynamic::{
    apply_resume_mcp_env, build_flag_settings_request, can_apply_flag_settings_live,
    is_flag_settings_unsupported,
};
use crate::claude::map::ClaudeTurnParser;
use crate::claude::probe::ClaudeInitCache;
use crate::claude::pump::{new_handshake_error_slot, pump_claude};
use crate::claude::quota::ClaudeQuotaCache;
use crate::process::PrivateTempFile;
use crate::redact::redact_mcp_secrets;
use crate::session_kit::{ConnSlot, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags, emit_turn_finished};
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, ProviderError};

pub(super) struct PendingApproval {
    pub channel: Arc<NdjsonChannel>,
    pub request_id: String,
    pub input: Value,
}

pub(super) struct PendingQuestion {
    pub channel: Arc<NdjsonChannel>,
    pub request_id: String,
    pub question_keys: Vec<String>,
    pub input: Value,
}

/// 待安装的新拉起常驻通道及其启动快照参数。
pub(super) struct LaunchedChannel {
    pub channel: Arc<NdjsonChannel>,
    pub activate_tx: oneshot::Sender<()>,
    pub model: String,
    pub effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
    pub reset_reason: Option<String>,
}

pub(super) type ControlWaiter = (usize, oneshot::Sender<Result<Value, ProviderError>>);

pub(super) struct ClaudeState {
    pub bin: PathBuf,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub mcp_servers: Vec<ExternalMcpServer>,
    pub auto_compact_tokens: Option<String>,
    pub system_prompt: Option<String>,
    pub events: mpsc::UnboundedSender<DriverEvent>,
    pub external_id: Mutex<Option<String>>,
    pub model_state: Mutex<ClaudeModelState>,
    pub permission: Mutex<PermissionMode>,
    pub channel: ConnSlot<NdjsonChannel>,
    /// 活跃/握手期通道弱引用镜像，供无 Tokio runtime 的同步 `Drop` 兜底强杀进程组（V50-062）。
    pub active_channel: SyncMutex<Option<Weak<NdjsonChannel>>>,
    /// 串行化进程启动与握手，绝不持 `channel` 锁跨越子进程初始化，确保 `stop()`/`process_status()` 零阻塞。
    pub ready_gate: Mutex<()>,
    pub approvals: PendingMap<PendingApproval>,
    pub questions: PendingMap<PendingQuestion>,
    /// 按 `(channel_ptr, request_id)` 去重在途审批与提问请求（V50-738）。
    pub in_flight_control_ids: SyncMutex<HashSet<(usize, String)>>,
    pub control_waiters: SyncMutex<HashMap<String, ControlWaiter>>,
    pub parser: Mutex<ClaudeTurnParser>,
    pub quota_cache: Arc<ClaudeQuotaCache>,
    pub init_cache: Arc<ClaudeInitCache>,
    pub flags: TurnFlags,
    /// 最近已发送输入的轮号；开轮、写入与收尾串行，采集基线期间不接收旧轮结果。
    pub sent_turn: Mutex<u64>,
    pub sent_turn_notify: Notify,
    /// 会话停机通知通道，确保 `spawn_and_init` 握手期间立即可响应 `stop()`。
    pub stopped_tx: watch::Sender<bool>,
    /// 原生打断发送后的兜底强停宽限期（毫秒）。
    pub cancel_grace_ms: AtomicU64,
}

impl ClaudeState {
    pub(super) fn wire_model(&self, model: &str, context_tier: Option<&str>) -> String {
        super::claude_wire_model_with_cache(model, context_tier, Some(&self.init_cache))
    }

    pub(super) fn release_control_id(&self, channel: &Arc<NdjsonChannel>, request_id: &str) {
        let owner_ptr = Arc::as_ptr(channel) as usize;
        self.in_flight_control_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(owner_ptr, request_id.to_owned()));
    }

    pub(super) fn abort_channel_sync(&self) -> Option<Arc<NdjsonChannel>> {
        self.active_channel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .and_then(|weak| weak.upgrade())
    }

    /// 主动摘槽回收常驻通道、广播 `alive: false` 并清空已应用模型态。
    pub(super) async fn detach_channel_and_reset_applied(&self, ch: &Arc<NdjsonChannel>) {
        let detached = self
            .channel
            .detach_if_and_shutdown(|cur| Arc::ptr_eq(cur, ch), &self.events, &self.flags)
            .await;
        if detached {
            let mut active = self
                .active_channel
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if active
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some_and(|cur| Arc::ptr_eq(&cur, ch))
            {
                active.take();
            }
        }
        self.model_state.lock().await.clear_applied();
    }

    pub(super) async fn ensure_channel(
        self: &Arc<Self>,
    ) -> Result<Arc<NdjsonChannel>, ProviderError> {
        let _ready = self.ready_gate.lock().await;
        self.flags.ensure_running()?;
        let (
            target_rev,
            raw_model,
            raw_tier,
            desired_model,
            desired_effort,
            desired_fast,
            desired_thinking,
            existing,
        ) = {
            let m = self.model_state.lock().await;
            let target = self.wire_model(&m.model, m.context_tier.as_deref());
            let existing = self.channel.get_alive().await;
            if let Some(ref ch) = existing
                && m.matches_applied(&target)
            {
                return Ok(Arc::clone(ch));
            }
            (
                m.revision,
                m.model.clone(),
                m.context_tier.clone(),
                target,
                m.effort.clone(),
                m.fast,
                m.thinking,
                existing,
            )
        };
        if let Some(existing) = existing {
            match self
                .reconcile_live_selection(
                    &existing,
                    &desired_model,
                    desired_effort.as_deref(),
                    desired_fast,
                    desired_thinking,
                )
                .await
            {
                Ok(ReconcileOutcome::Applied) => return Ok(existing),
                Ok(ReconcileOutcome::NeedsRestart) => {
                    self.detach_channel_and_reset_applied(&existing).await;
                }
                Err(err) => {
                    // 活跃轮延迟的 set_model 在下轮 ensure_channel 被拒后须回滚至最近有效目标，避免永久卡死（V50-740）。
                    let mut m = self.model_state.lock().await;
                    if m.revision == target_rev
                        && let Some(prev) = m.last_good_target.clone()
                    {
                        m.restore_target(prev);
                    }
                    return Err(err);
                }
            }
        }
        let saved_id = self.external_id.lock().await.clone();
        let mut reset_reason = None;
        let (channel, activate_tx) = match self
            .spawn_and_init(
                saved_id.as_deref(),
                &desired_model,
                desired_effort.as_deref(),
                desired_fast,
                desired_thinking,
            )
            .await
        {
            Ok(pair) => pair,
            Err(err)
                if saved_id.is_some()
                    && !self.flags.is_stopped()
                    && resume_session_missing(&err) =>
            {
                reset_reason = Some(format!("Claude 续聊失败，已自动回退新建会话: {err}"));
                self.spawn_and_init(
                    None,
                    &desired_model,
                    desired_effort.as_deref(),
                    desired_fast,
                    desired_thinking,
                )
                .await?
            }
            Err(err) => return Err(err),
        };
        let mut effective_model = self.wire_model(&raw_model, raw_tier.as_deref());
        if effective_model != desired_model
            && self.apply_model(&channel, &effective_model).await.is_err()
        {
            effective_model = desired_model;
        }
        self.install_channel(LaunchedChannel {
            channel,
            activate_tx,
            model: effective_model,
            effort: desired_effort,
            fast: desired_fast,
            thinking: desired_thinking,
            reset_reason,
        })
        .await
    }

    /// 锁外同步在线通道的模型与 `apply_flag_settings` 参数（由 `ready_gate` 串行保护）。
    /// 下发前先标脏 `applied_*`，确保中途取消/报错绝不留下陈旧的假“已同步”快照。
    pub(super) async fn reconcile_live_selection(
        &self,
        channel: &Arc<NdjsonChannel>,
        target_model: &str,
        target_effort: Option<&str>,
        target_fast: bool,
        target_thinking: bool,
    ) -> Result<ReconcileOutcome, ProviderError> {
        let (can_live, need_model, need_flags, prev_model, prev_effort, prev_fast) = {
            let m = self.model_state.lock().await;
            let can_live = can_apply_flag_settings_live(
                &m.applied_effort,
                target_effort,
                m.applied_thinking,
                target_thinking,
            );
            (
                can_live,
                m.applied_model.as_deref() != Some(target_model),
                !m.applied_effort.matches(target_effort) || m.applied_fast != Some(target_fast),
                m.applied_model.clone(),
                m.applied_effort.clone(),
                m.applied_fast,
            )
        };
        if !can_live {
            return Ok(ReconcileOutcome::NeedsRestart);
        }
        if need_model {
            self.model_state.lock().await.applied_model = None;
            match self.apply_model(channel, target_model).await {
                Ok(()) => {
                    if self.channel.generation_of(channel).await.is_some() {
                        self.model_state.lock().await.applied_model = Some(target_model.to_owned());
                    }
                }
                Err(err) => {
                    if is_explicit_control_rejection(&err, channel) {
                        self.model_state.lock().await.applied_model = prev_model;
                    }
                    return Err(err);
                }
            }
        }
        if need_flags {
            {
                let mut m = self.model_state.lock().await;
                m.applied_effort = AppliedEffort::Dirty;
                m.applied_fast = None;
            }
            let req = build_flag_settings_request(target_effort, target_fast);
            match self.send_control(channel, req).await {
                Ok(_) => {
                    if self.channel.generation_of(channel).await.is_some() {
                        let mut m = self.model_state.lock().await;
                        m.applied_effort =
                            AppliedEffort::from_option(target_effort.map(str::to_owned));
                        m.applied_fast = Some(target_fast);
                    }
                }
                Err(err) if is_flag_settings_unsupported(&err) => {
                    return Ok(ReconcileOutcome::NeedsRestart);
                }
                Err(err) => {
                    // 远端明确拒绝且通道存活时恢复原 applied_*，避免下轮误触发重启（V50-743）。
                    if is_explicit_control_rejection(&err, channel) {
                        let mut m = self.model_state.lock().await;
                        m.applied_effort = prev_effort;
                        m.applied_fast = prev_fast;
                    }
                    return Err(err);
                }
            }
        }
        if self.channel.generation_of(channel).await.is_some() {
            self.model_state.lock().await.mark_current_target_good();
        }
        Ok(ReconcileOutcome::Applied)
    }

    pub(super) async fn apply_model(
        &self,
        channel: &Arc<NdjsonChannel>,
        model: &str,
    ) -> Result<(), ProviderError> {
        let model = if model.is_empty() { "default" } else { model };
        self.send_control(channel, json!({"subtype":"set_model", "model":model}))
            .await?;
        Ok(())
    }

    async fn install_channel(
        &self,
        launched: LaunchedChannel,
    ) -> Result<Arc<NdjsonChannel>, ProviderError> {
        let LaunchedChannel {
            channel,
            activate_tx,
            model,
            effort,
            fast,
            thinking,
            reset_reason,
        } = launched;
        self.channel
            .install_and_notify(Arc::clone(&channel), &self.flags, &self.events)
            .await?;
        // 进程重启安装新通道后清空已消费 result 去重集合，防止新进程复用 uuid/request_id 吞掉 TurnFinished（V50-628）。
        self.parser.lock().await.clear_consumed_results();
        *self
            .active_channel
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(&channel));
        {
            let mut m = self.model_state.lock().await;
            m.applied_effort = AppliedEffort::from_option(effort);
            m.applied_fast = Some(fast);
            m.applied_thinking = Some(thinking);
            m.applied_model = Some(model);
            m.mark_current_target_good();
        }
        if let Some(reason) = reset_reason {
            *self.external_id.lock().await = None;
            self.parser.lock().await.clear_session_id();
            let reason = redact_mcp_secrets(&reason, &self.mcp_servers);
            let _ = self.events.send(DriverEvent::SessionReset { reason });
        }
        let _ = activate_tx.send(());
        Ok(channel)
    }

    async fn spawn_and_init(
        self: &Arc<Self>,
        resume_id: Option<&str>,
        model: &str,
        effort: Option<&str>,
        fast: bool,
        thinking: bool,
    ) -> Result<(Arc<NdjsonChannel>, oneshot::Sender<()>), ProviderError> {
        self.flags.ensure_running()?;
        let mcp_file = match encode_mcp_config(&self.mcp_servers) {
            Some(json) => Some(PrivateTempFile::create(
                "meshagent-claude-mcp",
                "json",
                &json,
            )?),
            None => None,
        };
        let mcp_path = mcp_file
            .as_ref()
            .map(|f| f.path().to_string_lossy().into_owned());
        let args = build_claude_args_with_options(&ClaudeLaunchArgs {
            resume_id,
            model,
            effort,
            mcp_config_path: mcp_path.as_deref(),
            auto_compact_tokens: self.auto_compact_tokens.as_deref(),
            system_prompt: self.system_prompt.as_deref(),
            fast,
            thinking,
        })?;
        let mut env = self.env.clone();
        apply_resume_mcp_env(
            &mut env,
            resume_id.is_some_and(|id| !id.is_empty()),
            !self.mcp_servers.is_empty(),
        );
        let (channel, rx) = NdjsonChannel::spawn(&self.bin, &args, &self.cwd, &env)?;
        let channel = Arc::new(channel);
        *self
            .active_channel
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(&channel));
        let (activate_tx, activate_rx) = oneshot::channel();
        let handshake_error = new_handshake_error_slot();
        let state_loop = Arc::clone(self);
        let ch_loop = Arc::clone(&channel);
        let ch_abort = Arc::clone(&channel);
        let err_loop = Arc::clone(&handshake_error);
        let mut pump_stopped_rx = self.stopped_tx.subscribe();
        tokio::spawn(async move {
            let needs_abort = {
                let mut pump = std::pin::pin!(pump_claude(
                    state_loop,
                    ch_loop,
                    rx,
                    activate_rx,
                    err_loop,
                    mcp_file,
                ));
                tokio::select! {
                    biased;
                    () = &mut pump => false,
                    () = async {
                        let _ = pump_stopped_rx.wait_for(|&stopped| stopped).await;
                    } => {
                        // 优先等待 `stop()` 优雅排空并让入站泵自然退出；若直接 drop 或子进程卡死，超时退出块释放 State 与私有临时文件。
                        tokio::time::timeout(STOP_DRAIN_TIMEOUT, &mut pump)
                            .await
                            .is_err()
                    }
                }
            };
            if needs_abort {
                ch_abort.shutdown().await;
            }
        });
        let mut stopped_rx = self.stopped_tx.subscribe();
        let init_resp = tokio::select! {
            biased;
            _ = async {
                if self.flags.is_stopped() {
                    return;
                }
                let _ = stopped_rx.wait_for(|&stopped| stopped).await;
            } => {
                channel.shutdown().await;
                return Err(ProviderError::Process("会话已停止".into()));
            }
            res = self.send_control_with_slot(
                &channel,
                json!({ "subtype": "initialize" }),
                Some(&handshake_error),
            ) => match res {
                Ok(resp) => resp,
                Err(err) => {
                    channel.shutdown().await;
                    return Err(err);
                }
            }
        };
        if self.init_cache.record_session_init(&init_resp) {
            self.quota_cache.clear();
        }
        Ok((channel, activate_tx))
    }

    pub(super) async fn finish_turn(
        &self,
        turn_gen: u64,
        ok: bool,
        interrupted: bool,
        error: Option<ErrorPayload>,
        usage: Option<TurnUsage>,
    ) {
        self.finish_turn_inner(turn_gen, None, ok, interrupted, error, usage)
            .await;
    }

    pub(super) async fn finish_turn_for_conn(
        &self,
        turn_gen: u64,
        channel: &Arc<NdjsonChannel>,
        ok: bool,
        interrupted: bool,
        error: Option<ErrorPayload>,
        usage: Option<TurnUsage>,
    ) {
        self.finish_turn_inner(turn_gen, Some(channel), ok, interrupted, error, usage)
            .await;
    }

    async fn finish_turn_inner(
        &self,
        turn_gen: u64,
        channel: Option<&Arc<NdjsonChannel>>,
        ok: bool,
        interrupted: bool,
        error: Option<ErrorPayload>,
        usage: Option<TurnUsage>,
    ) {
        let Some(cancelled) = ({
            let _gate = self.sent_turn.lock().await;
            self.flags.finish_turn(turn_gen)
        }) else {
            return;
        };
        self.sent_turn_notify.notify_waiters();
        let _ = tokio::time::timeout(
            STOP_DRAIN_TIMEOUT,
            self.cancel_pending_requests(channel, false),
        )
        .await;
        emit_turn_finished(&self.events, cancelled, ok, interrupted, error, usage);
    }

    /// `ClaudeSession::drop` 异步兜底回收：先立刻关停通道避免干等 STOP_DRAIN_TIMEOUT（V50-243），再清空待决请求表。
    pub(super) async fn shutdown_for_drop(&self) {
        self.channel.shutdown().await;
        let _ = self.abort_channel_sync();
        let _ = self.approvals.drain().await;
        let _ = self.questions.drain().await;
        self.in_flight_control_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub(super) async fn cancel_pending_requests(
        &self,
        channel: Option<&Arc<NdjsonChannel>>,
        interrupt: bool,
    ) {
        {
            let mut ids = self
                .in_flight_control_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match channel {
                Some(ch) => {
                    let owner_ptr = Arc::as_ptr(ch) as usize;
                    ids.retain(|(ptr, _)| *ptr != owner_ptr);
                }
                None => ids.clear(),
            }
        }
        let approvals = self
            .approvals
            .drain_matching(channel, |item, ch| Arc::ptr_eq(&item.channel, ch))
            .await;
        let questions = self
            .questions
            .drain_matching(channel, |q, ch| Arc::ptr_eq(&q.channel, ch))
            .await;
        for (ch, req_id, input) in approvals
            .into_iter()
            .map(|a| (a.channel, a.request_id, a.input))
            .chain(
                questions
                    .into_iter()
                    .map(|q| (q.channel, q.request_id, q.input)),
            )
        {
            let reply =
                build_permission_response(&req_id, ApprovalDecision::Deny, &input, interrupt);
            let _ = ch.send(&reply).await;
        }
    }
}

fn is_explicit_control_rejection(err: &ProviderError, channel: &NdjsonChannel) -> bool {
    matches!(err, ProviderError::Process(msg) if msg.starts_with(CONTROL_ERROR_PREFIX))
        && !channel.is_closed()
        && channel.is_writable()
}

#[cfg(test)]
pub(super) use crate::claude::control::{EXIT_REASON_PREFIX, result_error_with_code};
#[cfg(test)]
pub(super) use crate::claude::pump::handle_inbound_message;

#[cfg(test)]
#[path = "conn_tests.rs"]
pub(super) mod tests;
