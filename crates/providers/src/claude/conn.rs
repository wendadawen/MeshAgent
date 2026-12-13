//! Claude Code 常驻进程连接管理、参数拼装与入站流分派。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mesh_protocol::{
    ApprovalDecision, ErrorCode, ErrorPayload, ExternalMcpServer, PermissionMode, TurnUsage,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};
use tracing::warn;
use uuid::Uuid;

const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);

use crate::claude::control::{
    build_claude_args, build_control_error, build_control_request, build_permission_response,
    encode_mcp_config, parse_control_approval, parse_control_question, result_error,
};
use crate::claude::map::ClaudeTurnParser;
use crate::claude::quota::ClaudeQuotaCache;
use crate::process::{PrivateTempFile, redact_mcp_secrets};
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

type ControlWaiter = (usize, oneshot::Sender<Result<Value, ProviderError>>);

pub(super) struct ClaudeState {
    pub bin: PathBuf,
    pub scope: mesh_execution::SessionScope,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub mcp_servers: Vec<ExternalMcpServer>,
    pub auto_compact_tokens: Option<String>,
    pub system_prompt: Option<String>,
    pub events: mpsc::UnboundedSender<DriverEvent>,
    pub external_id: Mutex<Option<String>>,
    pub model: Mutex<String>,
    pub context_tier: Mutex<Option<String>>,
    pub effort: Mutex<Option<String>>,
    /// 当前存活进程实际启动时使用的 `--effort`，用于检测运行中修改强度后在下一轮自动重启生效。
    pub applied_effort: Mutex<Option<String>>,
    pub permission: Mutex<PermissionMode>,
    pub channel: Mutex<Option<Arc<NdjsonChannel>>>,
    /// 串行化进程启动与握手，绝不持 `channel` 锁跨越子进程初始化，确保 `stop()`/`process_status()` 零阻塞。
    pub ready_gate: Mutex<()>,
    pub approvals: Mutex<HashMap<String, PendingApproval>>,
    pub questions: Mutex<HashMap<String, PendingQuestion>>,
    pub control_waiters: Mutex<HashMap<String, ControlWaiter>>,
    pub parser: Mutex<ClaudeTurnParser>,
    pub quota_cache: Arc<ClaudeQuotaCache>,
    pub turn_active: AtomicBool,
    pub cancelled: AtomicBool,
    pub stopped: AtomicBool,
}

impl ClaudeState {
    pub(super) async fn ensure_channel(
        self: &Arc<Self>,
    ) -> Result<Arc<NdjsonChannel>, ProviderError> {
        let _ready = self.ready_gate.lock().await;
        if self.stopped.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        let desired_effort = self.effort.lock().await.clone();
        let old_to_stop = {
            let mut guard = self.channel.lock().await;
            if let Some(existing) = guard.as_ref()
                && !existing.is_closed()
            {
                if *self.applied_effort.lock().await == desired_effort {
                    return Ok(Arc::clone(existing));
                }
                guard.take()
            } else {
                None
            }
        };
        if let Some(old) = old_to_stop {
            old.shutdown().await;
        }

        let saved_id = self.external_id.lock().await.clone();
        let desired_model = super::claude_wire_model(
            &self.model.lock().await,
            self.context_tier.lock().await.as_deref(),
        );
        let desired_perm = *self.permission.lock().await;
        let mut reset_reason = None;
        let (channel, activate_tx) = match self
            .spawn_and_init(
                saved_id.as_deref(),
                &desired_model,
                desired_effort.as_deref(),
                desired_perm,
            )
            .await
        {
            Ok(pair) => pair,
            Err(err) if saved_id.is_some() && !self.stopped.load(Ordering::SeqCst) => {
                // 旧 `--resume` 会话失效时先确认回退新建成功，再清 external_id 并触发重建交接。
                reset_reason = Some(format!("Claude 续聊失败，已自动回退新建会话: {err}"));
                self.spawn_and_init(
                    None,
                    &desired_model,
                    desired_effort.as_deref(),
                    desired_perm,
                )
                .await?
            }
            Err(err) => return Err(err),
        };
        self.install_channel(channel, activate_tx, desired_effort, reset_reason)
            .await
    }

    async fn install_channel(
        &self,
        channel: Arc<NdjsonChannel>,
        activate_tx: oneshot::Sender<()>,
        desired_effort: Option<String>,
        reset_reason: Option<String>,
    ) -> Result<Arc<NdjsonChannel>, ProviderError> {
        {
            let mut guard = self.channel.lock().await;
            if self.stopped.load(Ordering::SeqCst) {
                drop(guard);
                channel.shutdown().await;
                return Err(ProviderError::Process("会话已停止".into()));
            }
            *self.applied_effort.lock().await = desired_effort;
            *guard = Some(Arc::clone(&channel));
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
        Ok(channel)
    }

    async fn spawn_and_init(
        self: &Arc<Self>,
        resume_id: Option<&str>,
        model: &str,
        effort: Option<&str>,
        permission: PermissionMode,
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
            permission,
            mcp_path.as_deref(),
            self.auto_compact_tokens.as_deref(),
            self.system_prompt.as_deref(),
        );
        let cmd = self.scope.agent(
            &self.bin,
            &self.cwd,
            mesh_protocol::ProviderKind::Claude,
            resume_id,
        );
        let (channel, rx) = NdjsonChannel::session(cmd, &args, &self.cwd, &self.env)?;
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

    /// 发送控制请求并等待匹配 `request_id` 的 `control_response`，绝不静默吞错。
    pub(super) async fn send_control(
        &self,
        channel: &Arc<NdjsonChannel>,
        request: Value,
    ) -> Result<Value, ProviderError> {
        let req_id = Uuid::new_v4().to_string();
        let owner_ptr = Arc::as_ptr(channel) as usize;
        let (tx, rx) = oneshot::channel();
        self.control_waiters
            .lock()
            .await
            .insert(req_id.clone(), (owner_ptr, tx));
        let frame = build_control_request(&req_id, request);
        if let Err(err) = channel.send(&frame).await {
            self.control_waiters.lock().await.remove(&req_id);
            return Err(err);
        }
        match tokio::time::timeout(CONTROL_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ProviderError::Process(
                "等待 Claude 控制回包时通道断开".into(),
            )),
            Err(_) => {
                self.control_waiters.lock().await.remove(&req_id);
                Err(ProviderError::Process("等待 Claude 控制回包超时".into()))
            }
        }
    }

    pub(super) async fn finish_turn(
        &self,
        ok: bool,
        interrupted: bool,
        error: Option<ErrorPayload>,
        usage: Option<TurnUsage>,
    ) {
        if !self.turn_active.swap(false, Ordering::SeqCst) {
            return;
        }
        self.cancel_pending_requests(false).await;
        let _ = self.events.send(DriverEvent::TurnFinished {
            ok,
            interrupted,
            error,
            usage,
        });
    }

    pub(super) async fn cancel_pending_requests(&self, interrupt: bool) {
        let items: Vec<PendingApproval> = {
            let mut map = self.approvals.lock().await;
            map.drain().map(|(_, item)| item).collect()
        };
        for item in items {
            let reply = build_permission_response(
                &item.request_id,
                ApprovalDecision::Deny,
                &item.input,
                interrupt,
            );
            let _ = item.channel.send(&reply).await;
        }
        let qs: Vec<PendingQuestion> = {
            let mut map = self.questions.lock().await;
            map.drain().map(|(_, item)| item).collect()
        };
        for q in qs {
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

fn is_active_uncancelled(state: &ClaudeState) -> bool {
    state.turn_active.load(Ordering::SeqCst)
        && !state.cancelled.load(Ordering::SeqCst)
        && !state.stopped.load(Ordering::SeqCst)
}

async fn is_current_channel(state: &ClaudeState, channel: &Arc<NdjsonChannel>) -> bool {
    state
        .channel
        .lock()
        .await
        .as_ref()
        .is_some_and(|cur| Arc::ptr_eq(cur, channel))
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
                    // 握手失败或会话已停：未激活通道严禁写入共享状态，仅排空至管道闭合。
                    while rx.recv().await.is_some() {}
                    break;
                }
                msg = rx.recv() => msg,
            }
        };
        let Some(msg) = next else {
            break;
        };
        if !activated {
            match msg.get("type").and_then(Value::as_str) {
                Some("control_response") => resolve_control_response(&state, &channel, &msg).await,
                Some("system") if msg.get("subtype").and_then(Value::as_str) == Some("init") => {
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

    let stderr = redact_mcp_secrets(&channel.stderr_snapshot().await, &state.mcp_servers);
    // 仅唤醒归属当前退出通道的控制请求，杜绝旧通道退出误杀新通道正在进行的 initialize 握手。
    let owner_ptr = Arc::as_ptr(&channel) as usize;
    let is_current = {
        let mut guard = state.channel.lock().await;
        if guard.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, &channel)) {
            *guard = None;
            true
        } else {
            false
        }
    };
    {
        let reason = if stderr.is_empty() {
            "Claude 常驻进程已退出".to_string()
        } else {
            format!("Claude 常驻进程退出: {stderr}")
        };
        let mut waiters = state.control_waiters.lock().await;
        let matching: Vec<String> = waiters
            .iter()
            .filter(|(_, (ptr, _))| *ptr == owner_ptr)
            .map(|(k, _)| k.clone())
            .collect();
        for key in matching {
            if let Some((_, waiter)) = waiters.remove(&key) {
                let _ = waiter.send(Err(ProviderError::Process(reason.clone())));
            }
        }
    }
    if !is_current {
        return;
    }

    if !stderr.is_empty() && !state.stopped.load(Ordering::SeqCst) {
        warn!("Claude 常驻进程退出，stderr: {stderr}");
    }
    if state.turn_active.load(Ordering::SeqCst) {
        let cancelled = state.cancelled.load(Ordering::SeqCst);
        let error = (!cancelled).then(|| ErrorPayload::new(ErrorCode::AgentExited, stderr));
        state.finish_turn(false, cancelled, error, None).await;
    }
    let _ = state
        .events
        .send(DriverEvent::ProcessStateChanged { alive: false });
}

async fn handle_inbound_message(
    state: &ClaudeState,
    channel: &Arc<NdjsonChannel>,
    msg: &Value,
) -> bool {
    let msg_type = msg.get("type").and_then(Value::as_str);
    if msg_type == Some("control_response") {
        resolve_control_response(state, channel, msg).await;
        return true;
    }
    if !is_current_channel(state, channel).await {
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
    let active = state.turn_active.load(Ordering::SeqCst);
    let cancelled = state.cancelled.load(Ordering::SeqCst) || state.stopped.load(Ordering::SeqCst);
    let is_init =
        msg_type == Some("system") && msg.get("subtype").and_then(Value::as_str) == Some("init");
    if !is_init && (!active || (cancelled && msg_type != Some("result"))) {
        return true;
    }
    let (events, finish) = state.parser.lock().await.push(msg);
    if !cancelled || is_init {
        for event in events {
            if let DriverEvent::ExternalId { external_id } = &event {
                *state.external_id.lock().await = Some(external_id.clone());
            }
            if matches!(event, DriverEvent::ToolStarted { .. }) && is_active_uncancelled(state) {
                channel.observe_tool_start().await;
            }
            if state.events.send(event).is_err() {
                channel.shutdown().await;
                return false;
            }
        }
    }
    if let Some((ok, err, usage)) = finish {
        let cancelled =
            state.cancelled.load(Ordering::SeqCst) || state.stopped.load(Ordering::SeqCst);
        let error = err.filter(|_| !cancelled).map(result_error);
        state
            .finish_turn(ok && !cancelled, cancelled, error, usage)
            .await;
    }
    true
}

async fn resolve_control_response(state: &ClaudeState, channel: &Arc<NdjsonChannel>, msg: &Value) {
    let Some(resp) = msg.get("response") else {
        return;
    };
    let Some(req_id) = resp
        .get("request_id")
        .or_else(|| msg.get("request_id"))
        .and_then(Value::as_str)
    else {
        return;
    };
    let owner_ptr = Arc::as_ptr(channel) as usize;
    let waiter = {
        let mut waiters = state.control_waiters.lock().await;
        if waiters
            .get(req_id)
            .is_some_and(|(ptr, _)| *ptr == owner_ptr)
        {
            waiters.remove(req_id).map(|(_, tx)| tx)
        } else {
            None
        }
    };
    let Some(waiter) = waiter else {
        return;
    };
    if resp.get("subtype").and_then(Value::as_str) == Some("error") {
        let detail = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Claude 控制指令被拒绝");
        let _ = waiter.send(Err(ProviderError::Process(detail.to_owned())));
    } else {
        let _ = waiter.send(Ok(resp.clone()));
    }
}

async fn reject_control_request(channel: &Arc<NdjsonChannel>, msg: &Value) {
    if let Some(parsed) = parse_control_approval(msg) {
        let reply = build_permission_response(
            &parsed.request_id,
            ApprovalDecision::Deny,
            &parsed.input,
            true,
        );
        let _ = channel.send(&reply).await;
    } else if let Some(rid) = msg.get("request_id").and_then(Value::as_str) {
        let _ = channel
            .send(&build_control_error(rid, "客户端未实现该控制请求"))
            .await;
    }
}

async fn handle_control_request(state: &ClaudeState, channel: &Arc<NdjsonChannel>, msg: &Value) {
    if !is_active_uncancelled(state) {
        reject_control_request(channel, msg).await;
        return;
    }
    if let Some(parsed_q) = parse_control_question(msg) {
        let question_id = Uuid::new_v4().to_string();
        let mut questions = state.questions.lock().await;
        if !is_active_uncancelled(state) {
            drop(questions);
            reject_control_request(channel, msg).await;
            return;
        }
        questions.insert(
            question_id.clone(),
            PendingQuestion {
                channel: Arc::clone(channel),
                request_id: parsed_q.request_id,
                question_keys: parsed_q.question_keys,
                input: parsed_q.input,
            },
        );
        let _ = state.events.send(DriverEvent::QuestionRequested {
            question_id,
            prompt: parsed_q.prompt,
            options: parsed_q.options,
            items: parsed_q.items,
            deferred: false,
        });
        return;
    }
    let Some(parsed) = parse_control_approval(msg) else {
        reject_control_request(channel, msg).await;
        return;
    };
    if *state.permission.lock().await == PermissionMode::Auto {
        if !is_active_uncancelled(state) {
            reject_control_request(channel, msg).await;
            return;
        }
        let reply = build_permission_response(
            &parsed.request_id,
            ApprovalDecision::Allow,
            &parsed.input,
            false,
        );
        let _ = channel.send(&reply).await;
        return;
    }

    let approval_id = Uuid::new_v4().to_string();
    let mut approvals = state.approvals.lock().await;
    if !is_active_uncancelled(state) {
        drop(approvals);
        reject_control_request(channel, msg).await;
        return;
    }
    approvals.insert(
        approval_id.clone(),
        PendingApproval {
            channel: Arc::clone(channel),
            request_id: parsed.request_id,
            input: parsed.input,
        },
    );
    let _ = state.events.send(DriverEvent::ApprovalRequested {
        approval_id,
        tool_name: parsed.tool_name,
        summary: parsed.summary,
        detail: parsed.detail,
    });
}

#[cfg(test)]
#[path = "conn_tests.rs"]
mod tests;
