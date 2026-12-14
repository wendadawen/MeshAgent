//! Claude Code 常驻进程连接管理、参数拼装与入站流分派。

use std::collections::HashMap;
use std::path::PathBuf;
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
    build_claude_args, build_control_request, build_permission_response, encode_mcp_config,
    exit_reason, handle_control_request, reject_control_request, resolve_control_response,
    result_error, resume_session_missing,
};
use crate::claude::map::ClaudeTurnParser;
use crate::claude::quota::ClaudeQuotaCache;
use crate::json_util::str_field;
use crate::process::PrivateTempFile;
use crate::session_kit::{
    ConnClosed, ConnSlot, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags, emit_turn_finished,
    on_conn_closed,
};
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

/// 收拢当前目标模型/窗口/强度及存活进程已应用的 `--effort`，避免四把碎片锁并发错位。
pub(super) struct ClaudeModelState {
    pub model: String,
    pub context_tier: Option<String>,
    pub effort: Option<String>,
    /// 当前存活进程实际启动时使用的 `--effort`，用于检测运行中修改强度后在下一轮自动重启生效。
    pub applied_effort: Option<String>,
    pub applied_model: String,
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
    pub flags: TurnFlags,
    /// 最近已发送输入的轮号；开轮、写入与收尾串行，采集基线期间不接收旧轮结果。
    pub sent_turn: Mutex<u64>,
}

impl ClaudeState {
    pub(super) async fn ensure_channel(
        self: &Arc<Self>,
    ) -> Result<Arc<NdjsonChannel>, ProviderError> {
        let _ready = self.ready_gate.lock().await;
        loop {
            self.flags.ensure_running()?;
            let (desired_model, desired_effort, action) = {
                let m = self.model_state.lock().await;
                let target = super::claude_wire_model(&m.model, m.context_tier.as_deref());
                let action = if let Some(existing) = self.channel.get_alive().await {
                    if m.applied_effort == m.effort {
                        if m.applied_model == target {
                            return Ok(existing);
                        }
                        Some((existing, false))
                    } else {
                        Some((existing, true))
                    }
                } else {
                    None
                };
                (target, m.effort.clone(), action)
            };
            // 在锁外执行控制请求与进程回收，避免慢 I/O 堵塞并发 `set_model` / `interrupt`。
            if let Some((existing, restart)) = action {
                if restart {
                    existing.shutdown().await;
                    let _ = self
                        .channel
                        .clear_if(|cur| Arc::ptr_eq(cur, &existing))
                        .await;
                } else {
                    self.apply_model(&existing, &desired_model).await?;
                    let mut m = self.model_state.lock().await;
                    m.applied_model = desired_model.clone();
                    let next_target = super::claude_wire_model(&m.model, m.context_tier.as_deref());
                    if m.applied_effort == m.effort && next_target == m.applied_model {
                        return Ok(existing);
                    }
                    continue;
                }
            }
            let saved_id = self.external_id.lock().await.clone();
            let mut reset_reason = None;
            let (channel, activate_tx) = match self
                .spawn_and_init(
                    saved_id.as_deref(),
                    &desired_model,
                    desired_effort.as_deref(),
                )
                .await
            {
                Ok(pair) => pair,
                Err(err)
                    if saved_id.is_some()
                        && !self.flags.is_stopped()
                        && resume_session_missing(&err) =>
                {
                    // 仅当旧 `--resume` 会话明确不存在时才先确认回退新建成功，再清 external_id 并触发重建交接。
                    reset_reason = Some(format!("Claude 续聊失败，已自动回退新建会话: {err}"));
                    self.spawn_and_init(None, &desired_model, desired_effort.as_deref())
                        .await?
                }
                Err(err) => return Err(err),
            };
            if let Some(live) = self
                .install_channel(
                    channel,
                    activate_tx,
                    &desired_model,
                    desired_effort,
                    reset_reason,
                )
                .await?
            {
                return Ok(live);
            }
        }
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
        channel: Arc<NdjsonChannel>,
        activate_tx: oneshot::Sender<()>,
        launched_model: &str,
        launched_effort: Option<String>,
        reset_reason: Option<String>,
    ) -> Result<Option<Arc<NdjsonChannel>>, ProviderError> {
        let mut applied_model = launched_model.to_owned();
        loop {
            let need_model = {
                let m = self.model_state.lock().await;
                if m.effort != launched_effort {
                    drop(m);
                    channel.shutdown().await;
                    return Ok(None);
                }
                let target = super::claude_wire_model(&m.model, m.context_tier.as_deref());
                (target != applied_model).then_some(target)
            };
            if let Some(target) = need_model {
                if let Err(err) = self.apply_model(&channel, &target).await {
                    channel.shutdown().await;
                    return Err(err);
                }
                applied_model = target;
                continue;
            }
            let mut m = self.model_state.lock().await;
            if m.effort != launched_effort {
                drop(m);
                channel.shutdown().await;
                return Ok(None);
            }
            let target = super::claude_wire_model(&m.model, m.context_tier.as_deref());
            if target != applied_model {
                continue;
            }
            self.channel
                .install(Arc::clone(&channel), &self.flags)
                .await?;
            m.applied_effort = launched_effort;
            m.applied_model = applied_model;
            break;
        }
        if let Some(reason) = reset_reason {
            *self.external_id.lock().await = None;
            self.parser.lock().await.clear_session_id();
            let _ = self.events.send(DriverEvent::SessionReset { reason });
        }
        let _ = activate_tx.send(());
        let _ = self
            .events
            .send(DriverEvent::ProcessStateChanged { alive: true });
        Ok(Some(channel))
    }

    async fn spawn_and_init(
        self: &Arc<Self>,
        resume_id: Option<&str>,
        model: &str,
        effort: Option<&str>,
    ) -> Result<(Arc<NdjsonChannel>, oneshot::Sender<()>), ProviderError> {
        // 将 MCP 配置（含环境变量凭据）写入 0o600 私有临时文件，避免经 CLI `argv` 泄露给本机 `ps`。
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
        let args = build_claude_args(
            resume_id,
            model,
            effort,
            mcp_path.as_deref(),
            self.auto_compact_tokens.as_deref(),
            self.system_prompt.as_deref(),
        );
        let (channel, rx) = NdjsonChannel::spawn(&self.bin, &args, &self.cwd, &self.env)?;
        let channel = Arc::new(channel);
        let (activate_tx, activate_rx) = oneshot::channel();
        let state_loop = Arc::clone(self);
        let ch_loop = Arc::clone(&channel);
        tokio::spawn(async move {
            pump_claude(state_loop, ch_loop, rx, activate_rx, mcp_file).await;
        });
        if let Err(err) = self
            .send_control(&channel, json!({ "subtype": "initialize" }))
            .await
        {
            channel.shutdown().await;
            return Err(err);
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
        let cancelled = {
            let _gate = self.sent_turn.lock().await;
            self.flags.finish_turn(turn_gen)
        };
        let Some(cancelled) = cancelled else {
            return;
        };
        let _ = tokio::time::timeout(STOP_DRAIN_TIMEOUT, self.cancel_pending_requests(false)).await;
        emit_turn_finished(&self.events, cancelled, ok, interrupted, error, usage);
    }

    pub(super) async fn cancel_pending_requests(&self, interrupt: bool) {
        for item in self.approvals.drain().await {
            let reply = build_permission_response(
                &item.request_id,
                ApprovalDecision::Deny,
                &item.input,
                interrupt,
            );
            let _ = item.channel.send(&reply).await;
        }
        for q in self.questions.drain().await {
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

async fn pump_claude(
    state: Arc<ClaudeState>,
    channel: Arc<NdjsonChannel>,
    mut rx: mpsc::Receiver<Value>,
    mut activate_rx: oneshot::Receiver<()>,
    _mcp_file: Option<PrivateTempFile>,
) {
    let mut activated = false;
    let mut pending_init: Option<Value> = None;
    loop {
        let next = if activated {
            rx.recv().await
        } else {
            tokio::select! {
                biased;
                res = &mut activate_rx => {
                    if res.is_ok() {
                        activated = true;
                        if let Some(init_msg) = pending_init.take()
                            && !handle_inbound_message(&state, &channel, &init_msg).await
                        {
                            break;
                        }
                        continue;
                    }
                    // 握手任务被取消，立即回收进程并释放临时 MCP 文件。
                    channel.shutdown().await;
                    break;
                }
                msg = rx.recv() => msg,
            }
        };
        let Some(msg) = next else {
            break;
        };
        if !activated {
            match str_field(&msg, "type") {
                Some("control_response") => resolve_control_response(&state, &channel, &msg).await,
                Some("system") if str_field(&msg, "subtype") == Some("init") => {
                    pending_init = Some(msg);
                }
                Some("control_request") => reject_control_request(&channel, &msg).await,
                _ => {}
            }
            continue;
        }
        if !handle_inbound_message(&state, &channel, &msg).await {
            break;
        }
    }

    let raw_stderr = channel.stderr_snapshot().await;
    wake_control_waiters(&state, &channel, &raw_stderr);
    on_conn_closed(
        &state.channel,
        |cur| Arc::ptr_eq(cur, &channel),
        ConnClosed {
            driver: "Claude",
            stderr: &raw_stderr,
            mcp_servers: &state.mcp_servers,
            flags: &state.flags,
            events: &state.events,
        },
        |turn_gen, cancelled, error| state.finish_turn(turn_gen, false, cancelled, error, None),
    )
    .await;
}

/// 仅唤醒归属退出通道的控制请求，杜绝旧通道退出误杀新通道正在进行的 initialize 握手。
fn wake_control_waiters(state: &ClaudeState, channel: &Arc<NdjsonChannel>, raw_stderr: &str) {
    let owner_ptr = Arc::as_ptr(channel) as usize;
    let reason = exit_reason(state, raw_stderr);
    let mut waiters = state
        .control_waiters
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut to_wake = Vec::new();
    let taken = std::mem::take(&mut *waiters);
    for (k, (ptr, tx)) in taken {
        if ptr == owner_ptr {
            to_wake.push(tx);
        } else {
            waiters.insert(k, (ptr, tx));
        }
    }
    drop(waiters);
    for waiter in to_wake {
        let _ = waiter.send(Err(ProviderError::Process(reason.clone())));
    }
}

async fn handle_inbound_message(
    state: &ClaudeState,
    channel: &Arc<NdjsonChannel>,
    msg: &Value,
) -> bool {
    let msg_type = str_field(msg, "type");
    if msg_type == Some("control_response") {
        resolve_control_response(state, channel, msg).await;
        return true;
    }
    if !state.channel.is_current(channel).await {
        if msg_type == Some("control_request") {
            reject_control_request(channel, msg).await;
        }
        return true;
    }
    if msg_type == Some("control_request") {
        handle_control_request(state, channel, msg).await;
        return true;
    }
    if msg.get("rate_limits").is_some() || msg.get("rate_limit_info").is_some() {
        state.quota_cache.record_msg(msg);
    }
    let turn_gen = state.flags.current();
    let cancelled = state.flags.is_cancelled() || state.flags.is_stopped();
    let is_init = msg_type == Some("system") && str_field(msg, "subtype") == Some("init");
    if !is_init
        && (turn_gen.is_none()
            || (cancelled && msg_type != Some("result"))
            || Some(*state.sent_turn.lock().await) != turn_gen
            || state.flags.current() != turn_gen)
    {
        return true;
    }
    let (events, finish) = state.parser.lock().await.push(msg);
    if !cancelled || is_init {
        for event in events {
            if let DriverEvent::ExternalId { external_id } = &event {
                *state.external_id.lock().await = Some(external_id.clone());
            }
            if matches!(event, DriverEvent::ToolStarted { .. })
                && state.flags.is_active_uncancelled()
            {
                channel.observe_tool_start().await;
            }
            if state.events.send(event).is_err() {
                channel.shutdown().await;
                return false;
            }
        }
    }
    if let (Some(turn_gen), Some((ok, err, usage))) = (turn_gen, finish) {
        let cancelled = state.flags.is_cancelled() || state.flags.is_stopped();
        let error = err.filter(|_| !cancelled).map(result_error);
        state
            .finish_turn(turn_gen, ok && !cancelled, cancelled, error, usage)
            .await;
    }
    true
}

#[cfg(test)]
pub(super) use crate::claude::control::EXIT_REASON_PREFIX;

#[cfg(test)]
#[path = "conn_tests.rs"]
mod tests;
