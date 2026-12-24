//! Claude Code 常驻进程连接管理、参数拼装与入站流分派。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::Duration;

use mesh_protocol::{ApprovalDecision, ErrorPayload, ExternalMcpServer, PermissionMode, TurnUsage};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};
use uuid::Uuid;

#[cfg(not(test))]
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const CONTROL_TIMEOUT: Duration = Duration::from_millis(500);

use crate::claude::control::{
    ClaudeLaunchArgs, build_claude_args_with_options, build_control_request,
    build_permission_response, encode_mcp_config, exit_reason, resume_session_missing,
};
pub(super) use crate::claude::dynamic::{ClaudeModelState, ReconcileOutcome};
use crate::claude::dynamic::{
    apply_resume_mcp_env, build_flag_settings_request, can_apply_flag_settings_live,
    is_flag_settings_unsupported,
};
use crate::claude::map::ClaudeTurnParser;
use crate::claude::probe::ClaudeInitCache;
use crate::claude::pump::pump_claude;
use crate::claude::quota::ClaudeQuotaCache;
use crate::process::{PrivateTempFile, redact_mcp_secrets};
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

type ControlWaiter = (usize, oneshot::Sender<Result<Value, ProviderError>>);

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
    /// 串行化进程启动与握手，绝不持 `channel` 锁跨越子进程初始化，确保 `stop()`/`process_status()` 零阻塞。
    pub ready_gate: Mutex<()>,
    pub approvals: PendingMap<PendingApproval>,
    pub questions: PendingMap<PendingQuestion>,
    pub control_waiters: SyncMutex<HashMap<String, ControlWaiter>>,
    pub parser: Mutex<ClaudeTurnParser>,
    pub quota_cache: Arc<ClaudeQuotaCache>,
    pub init_cache: Arc<ClaudeInitCache>,
    pub flags: TurnFlags,
    /// 最近已发送输入的轮号；开轮、写入与收尾串行，采集基线期间不接收旧轮结果。
    pub sent_turn: Mutex<u64>,
    /// 原生打断发送后的兜底强停宽限期（毫秒）。
    pub cancel_grace_ms: AtomicU64,
}

impl ClaudeState {
    pub(super) fn wire_model(&self, model: &str, context_tier: Option<&str>) -> String {
        super::claude_wire_model_with_cache(model, context_tier, Some(&self.init_cache))
    }
    /// 主动摘槽回收常驻通道、广播 `alive: false` 并清空已应用模型态。
    pub(super) async fn detach_channel_and_reset_applied(&self, ch: &Arc<NdjsonChannel>) {
        self.channel
            .detach_if_and_shutdown(|cur| Arc::ptr_eq(cur, ch), &self.events, &self.flags)
            .await;
        self.model_state.lock().await.clear_applied();
    }

    pub(super) async fn ensure_channel(
        self: &Arc<Self>,
    ) -> Result<Arc<NdjsonChannel>, ProviderError> {
        let _ready = self.ready_gate.lock().await;
        self.flags.ensure_running()?;
        let (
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
                && can_apply_flag_settings_live(
                    m.applied_effort.as_deref(),
                    m.effort.as_deref(),
                    m.applied_thinking,
                    m.thinking,
                )
                && m.applied_model == target
                && m.applied_effort == m.effort
                && m.applied_fast == Some(m.fast)
            {
                return Ok(Arc::clone(ch));
            }
            (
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
                .await?
            {
                ReconcileOutcome::Applied => return Ok(existing),
                ReconcileOutcome::NeedsRestart => {
                    self.detach_channel_and_reset_applied(&existing).await;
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
    /// `is_flag_settings_unsupported` 仅作用于 `apply_flag_settings` 失败，绝不误伤 `set_model` 错误。
    pub(super) async fn reconcile_live_selection(
        &self,
        channel: &Arc<NdjsonChannel>,
        target_model: &str,
        target_effort: Option<&str>,
        target_fast: bool,
        target_thinking: bool,
    ) -> Result<ReconcileOutcome, ProviderError> {
        let (can_live, need_model, need_flags) = {
            let m = self.model_state.lock().await;
            let can_live = can_apply_flag_settings_live(
                m.applied_effort.as_deref(),
                target_effort,
                m.applied_thinking,
                target_thinking,
            );
            (
                can_live,
                m.applied_model != target_model,
                m.applied_effort.as_deref() != target_effort || m.applied_fast != Some(target_fast),
            )
        };
        if !can_live {
            return Ok(ReconcileOutcome::NeedsRestart);
        }
        if need_model {
            if let Err(err) = self.apply_model(channel, target_model).await {
                self.model_state.lock().await.applied_model.clear();
                return Err(err);
            }
            self.model_state.lock().await.applied_model = target_model.to_owned();
        }
        if need_flags {
            match self
                .apply_flag_settings(channel, target_effort, target_fast)
                .await
            {
                Ok(()) => {
                    let mut m = self.model_state.lock().await;
                    m.applied_effort = target_effort.map(str::to_owned);
                    m.applied_fast = Some(target_fast);
                }
                Err(err) if is_flag_settings_unsupported(&err) => {
                    return Ok(ReconcileOutcome::NeedsRestart);
                }
                Err(err) => {
                    let mut m = self.model_state.lock().await;
                    m.applied_effort = None;
                    m.applied_fast = None;
                    return Err(err);
                }
            }
        }
        Ok(ReconcileOutcome::Applied)
    }

    pub(super) async fn apply_flag_settings(
        &self,
        channel: &Arc<NdjsonChannel>,
        effort: Option<&str>,
        fast: bool,
    ) -> Result<(), ProviderError> {
        let req = build_flag_settings_request(effort, fast);
        self.send_control(channel, req).await?;
        Ok(())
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
            .install(Arc::clone(&channel), &self.flags)
            .await?;
        {
            let mut m = self.model_state.lock().await;
            m.applied_effort = effort;
            m.applied_fast = Some(fast);
            m.applied_thinking = Some(thinking);
            m.applied_model = model;
        }
        if let Some(reason) = reset_reason {
            *self.external_id.lock().await = None;
            self.parser.lock().await.clear_session_id();
            let reason = redact_mcp_secrets(&reason, &self.mcp_servers);
            let _ = self.events.send(DriverEvent::SessionReset { reason });
        }
        let _ = activate_tx.send(());
        let _ = self
            .events
            .send(DriverEvent::ProcessStateChanged { alive: true });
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
        });
        let mut env = self.env.clone();
        apply_resume_mcp_env(
            &mut env,
            resume_id.is_some_and(|id| !id.is_empty()),
            !self.mcp_servers.is_empty(),
        );
        let (channel, rx) = NdjsonChannel::spawn(&self.bin, &args, &self.cwd, &env)?;
        let channel = Arc::new(channel);
        let (activate_tx, activate_rx) = oneshot::channel();
        let state_loop = Arc::clone(self);
        let ch_loop = Arc::clone(&channel);
        tokio::spawn(async move {
            pump_claude(state_loop, ch_loop, rx, activate_rx, mcp_file).await;
        });
        let init_resp = match self
            .send_control(&channel, json!({ "subtype": "initialize" }))
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                channel.shutdown().await;
                return Err(err);
            }
        };
        if self.init_cache.record_session_init(&init_resp) {
            self.quota_cache.clear();
        }
        Ok((channel, activate_tx))
    }

    /// 发送控制请求并等待匹配 `request_id` 的 `control_response`，取消/超时自动回收等待项。
    pub(super) async fn send_control(
        &self,
        channel: &Arc<NdjsonChannel>,
        request: Value,
    ) -> Result<Value, ProviderError> {
        struct WaiterGuard<'a> {
            waiters: &'a SyncMutex<HashMap<String, ControlWaiter>>,
            req_id: Option<String>,
        }
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                if let Some(id) = self.req_id.take() {
                    self.waiters
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                }
            }
        }
        let req_id = Uuid::new_v4().to_string();
        let owner_ptr = Arc::as_ptr(channel) as usize;
        let (tx, rx) = oneshot::channel();
        self.control_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req_id.clone(), (owner_ptr, tx));
        let mut guard = WaiterGuard {
            waiters: &self.control_waiters,
            req_id: Some(req_id.clone()),
        };
        let is_init = request.get("subtype").and_then(Value::as_str) == Some("initialize");
        let frame = build_control_request(&req_id, request);
        if let Err(err) = channel.send(&frame).await {
            if channel.is_closed() {
                let stderr = channel.stderr_snapshot().await;
                return Err(ProviderError::Process(exit_reason(self, &stderr)));
            }
            let stderr = channel.stderr_snapshot().await;
            if !stderr.is_empty() && is_init {
                return Err(ProviderError::Process(exit_reason(self, &stderr)));
            }
            return Err(err);
        }
        match tokio::time::timeout(CONTROL_TIMEOUT, rx).await {
            Ok(Ok(result)) => {
                guard.req_id = None;
                result
            }
            Ok(Err(_)) => Err(ProviderError::Process(
                "等待 Claude 控制回包时通道断开".into(),
            )),
            Err(_) => Err(ProviderError::Process("等待 Claude 控制回包超时".into())),
        }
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
        let cancelled = {
            let _gate = self.sent_turn.lock().await;
            self.flags.finish_turn(turn_gen)
        };
        let Some(cancelled) = cancelled else {
            return;
        };
        let _ = tokio::time::timeout(
            STOP_DRAIN_TIMEOUT,
            self.cancel_pending_requests(channel, false),
        )
        .await;
        emit_turn_finished(&self.events, cancelled, ok, interrupted, error, usage);
    }

    pub(super) async fn cancel_pending_requests(
        &self,
        channel: Option<&Arc<NdjsonChannel>>,
        interrupt: bool,
    ) {
        let approvals = self
            .approvals
            .drain_matching(channel, |item, ch| Arc::ptr_eq(&item.channel, ch))
            .await;
        for item in approvals {
            let reply = build_permission_response(
                &item.request_id,
                ApprovalDecision::Deny,
                &item.input,
                interrupt,
            );
            let _ = item.channel.send(&reply).await;
        }
        let questions = self
            .questions
            .drain_matching(channel, |q, ch| Arc::ptr_eq(&q.channel, ch))
            .await;
        for q in questions {
            let reply = build_permission_response(
                &q.request_id,
                ApprovalDecision::Deny,
                &q.input,
                interrupt,
            );
            let _ = q.channel.send(&reply).await;
        }
    }
}

#[cfg(test)]
impl ClaudeState {
    pub(super) fn for_test(
        permission: PermissionMode,
        external_id: Option<&str>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<DriverEvent>) {
        let (events, rx) = mpsc::unbounded_channel();
        let ext = external_id.map(str::to_owned);
        let state = Arc::new(Self {
            bin: PathBuf::from("claude"),
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            mcp_servers: Vec::new(),
            auto_compact_tokens: None,
            system_prompt: None,
            events,
            external_id: Mutex::new(ext.clone()),
            model_state: Mutex::new(ClaudeModelState {
                model: "sonnet".into(),
                applied_model: "sonnet".into(),
                applied_fast: Some(false),
                ..Default::default()
            }),
            permission: Mutex::new(permission),
            channel: ConnSlot::default(),
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            questions: PendingMap::default(),
            control_waiters: std::sync::Mutex::new(HashMap::new()),
            parser: Mutex::new(ClaudeTurnParser::new(ext)),
            quota_cache: Arc::new(ClaudeQuotaCache::default()),
            init_cache: Arc::new(ClaudeInitCache::default()),
            flags: TurnFlags::default(),
            sent_turn: Mutex::new(0),
            cancel_grace_ms: AtomicU64::new(5_000),
        });
        (state, rx)
    }
}

#[cfg(test)]
pub(super) use crate::claude::control::{EXIT_REASON_PREFIX, result_error_with_code};
#[cfg(test)]
pub(super) use crate::claude::pump::handle_inbound_message;

#[cfg(test)]
#[path = "conn_tests.rs"]
pub(super) mod tests;
