//! Claude Code 常驻双向 `stream-json` 会话实现（复用 `stdio::ndjson`，支持 Ask 交互审批与热切控制）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ExternalMcpServer, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::warn;
use uuid::Uuid;

use crate::claude::control::{
    build_control_error, build_control_request, build_permission_response, claude_permission_mode,
    encode_mcp_config, parse_control_approval,
};
use crate::claude::map::ClaudeTurnParser;
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionLaunchSpec};

struct PendingApproval {
    channel: Arc<NdjsonChannel>,
    request_id: String,
    input: Value,
}

struct ClaudeState {
    bin: PathBuf,
    cwd: PathBuf,
    env: Vec<(String, String)>,
    mcp_servers: Vec<ExternalMcpServer>,
    events: mpsc::UnboundedSender<DriverEvent>,
    external_id: Mutex<Option<String>>,
    model: Mutex<String>,
    permission: Mutex<PermissionMode>,
    channel: Mutex<Option<Arc<NdjsonChannel>>>,
    approvals: Mutex<HashMap<String, PendingApproval>>,
    parser: Mutex<ClaudeTurnParser>,
    turn_active: AtomicBool,
    cancelled: AtomicBool,
    stopped: AtomicBool,
}

pub(crate) struct ClaudeSession {
    state: Arc<ClaudeState>,
}

impl ClaudeSession {
    pub(crate) fn open(
        bin: PathBuf,
        spec: SessionLaunchSpec,
    ) -> Result<(Self, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let external_id = spec
            .external_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let has_id = external_id.is_some();
        let (events, rx) = mpsc::unbounded_channel();
        if let Some(id) = &external_id {
            let _ = events.send(DriverEvent::ExternalId {
                external_id: id.clone(),
            });
        }
        let state = Arc::new(ClaudeState {
            bin,
            cwd: spec.cwd,
            env: spec.env,
            mcp_servers: spec.mcp_servers,
            events,
            external_id: Mutex::new(external_id),
            model: Mutex::new(spec.model),
            permission: Mutex::new(spec.permission),
            channel: Mutex::new(None),
            approvals: Mutex::new(HashMap::new()),
            parser: Mutex::new(ClaudeTurnParser::new(has_id)),
            turn_active: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
        });
        Ok((Self { state }, rx))
    }
}

impl ClaudeState {
    async fn ensure_channel(self: &Arc<Self>) -> Result<Arc<NdjsonChannel>, ProviderError> {
        let mut guard = self.channel.lock().await;
        if self.stopped.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        if let Some(existing) = guard.as_ref()
            && !existing.is_closed()
        {
            return Ok(Arc::clone(existing));
        }

        let saved_id = self.external_id.lock().await.clone();
        let desired_model = self.model.lock().await.clone();
        let desired_perm = *self.permission.lock().await;
        let args = build_claude_args(
            saved_id.as_deref(),
            &desired_model,
            desired_perm,
            &self.mcp_servers,
        );
        let (channel, rx) = NdjsonChannel::spawn(&self.bin, &args, &self.cwd, &self.env)?;
        let channel = Arc::new(channel);

        // 发起 SDK 控制协议握手，开启 host 权限审批回调、热切模型/权限与原生打断。
        let init_frame = build_control_request(
            &Uuid::new_v4().to_string(),
            json!({ "subtype": "initialize" }),
        );
        if let Err(err) = channel.send(&init_frame).await {
            channel.shutdown().await;
            return Err(err);
        }

        *guard = Some(Arc::clone(&channel));
        let state_loop = Arc::clone(self);
        let ch_loop = Arc::clone(&channel);
        tokio::spawn(async move {
            pump_claude(state_loop, ch_loop, rx).await;
        });
        Ok(channel)
    }

    async fn finish_turn(&self, ok: bool, error: Option<String>) {
        if !self.turn_active.swap(false, Ordering::SeqCst) {
            return;
        }
        self.cancel_pending_approvals(false).await;
        let _ = self.events.send(DriverEvent::TurnFinished { ok, error });
    }

    async fn cancel_pending_approvals(&self, interrupt: bool) {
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
    }
}

#[async_trait]
impl DriverSession for ClaudeSession {
    async fn send_turn(&self, text: &str) -> Result<(), ProviderError> {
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
        self.state.parser.lock().await.reset_turn();

        let state = Arc::clone(&self.state);
        let prompt = text.to_string();
        tokio::spawn(async move {
            let channel = match state.ensure_channel().await {
                Ok(ch) => ch,
                Err(err) => {
                    state.finish_turn(false, Some(err.to_string())).await;
                    return;
                }
            };
            let frame = json!({
                "type": "user",
                "message": { "role": "user", "content": prompt }
            });
            if let Err(err) = channel.send(&frame).await {
                state.finish_turn(false, Some(err.to_string())).await;
            }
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
        let reply =
            build_permission_response(&pending.request_id, decision, &pending.input, false);
        pending.channel.send(&reply).await
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        if !self.state.turn_active.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.state.cancelled.store(true, Ordering::SeqCst);
        self.state.cancel_pending_approvals(true).await;
        if let Some(ch) = self.state.channel.lock().await.clone()
            && !ch.is_closed()
        {
            let frame = build_control_request(
                &Uuid::new_v4().to_string(),
                json!({ "subtype": "interrupt" }),
            );
            let _ = ch.send(&frame).await;
        }
        Ok(())
    }

    async fn set_model(&self, model: &str) -> Result<(), ProviderError> {
        *self.state.model.lock().await = model.to_string();
        if let Some(ch) = self.state.channel.lock().await.clone()
            && !ch.is_closed()
            && !model.trim().is_empty()
            && model != "default"
        {
            let frame = build_control_request(
                &Uuid::new_v4().to_string(),
                json!({ "subtype": "set_model", "model": model.trim() }),
            );
            let _ = ch.send(&frame).await;
        }
        Ok(())
    }

    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError> {
        *self.state.permission.lock().await = permission;
        if let Some(ch) = self.state.channel.lock().await.clone()
            && !ch.is_closed()
        {
            let frame = build_control_request(
                &Uuid::new_v4().to_string(),
                json!({
                    "subtype": "set_permission_mode",
                    "mode": claude_permission_mode(permission),
                }),
            );
            let _ = ch.send(&frame).await;
        }
        Ok(())
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        self.send_turn("/compact").await
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        self.state.stopped.store(true, Ordering::SeqCst);
        self.state.cancelled.store(true, Ordering::SeqCst);
        self.state.cancel_pending_approvals(true).await;
        if let Some(ch) = self.state.channel.lock().await.take() {
            ch.shutdown().await;
        }
        Ok(())
    }
}

fn build_claude_args(
    resume_id: Option<&str>,
    model: &str,
    permission: PermissionMode,
    mcp_servers: &[ExternalMcpServer],
) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        "--input-format=stream-json".to_string(),
        "--output-format=stream-json".to_string(),
        "--verbose".to_string(),
        "--include-partial-messages".to_string(),
        "--permission-prompts=host".to_string(),
        "--allow-dangerously-skip-permissions".to_string(),
        "--permission-mode".to_string(),
        claude_permission_mode(permission).to_string(),
    ];
    if let Some(id) = resume_id.filter(|id| !id.is_empty()) {
        args.push("--resume".to_string());
        args.push(id.to_string());
    }
    if !model.trim().is_empty() && model != "default" {
        args.push("--model".to_string());
        args.push(model.trim().to_string());
    }
    if let Some(mcp_json) = encode_mcp_config(mcp_servers) {
        args.push("--mcp-config".to_string());
        args.push(mcp_json);
    }
    args
}

async fn pump_claude(
    state: Arc<ClaudeState>,
    channel: Arc<NdjsonChannel>,
    mut rx: mpsc::UnboundedReceiver<Value>,
) {
    while let Some(msg) = rx.recv().await {
        if msg.get("type").and_then(Value::as_str) == Some("control_request") {
            handle_control_request(&state, &channel, &msg).await;
            continue;
        }
        let (events, finish) = state.parser.lock().await.push(&msg);
        for event in events {
            if let DriverEvent::ExternalId { external_id } = &event {
                *state.external_id.lock().await = Some(external_id.clone());
            }
            if state.events.send(event).is_err() {
                return;
            }
        }
        if let Some((ok, err)) = finish {
            let cancelled = state.cancelled.load(Ordering::SeqCst);
            let final_err = if cancelled {
                Some("已打断".into())
            } else {
                err
            };
            state.finish_turn(ok && !cancelled, final_err).await;
        }
    }

    let stderr = channel.stderr_snapshot().await;
    if !stderr.is_empty() && !state.stopped.load(Ordering::SeqCst) {
        warn!("Claude 常驻进程退出，stderr: {stderr}");
    }
    if state.turn_active.load(Ordering::SeqCst) {
        let msg = if state.cancelled.load(Ordering::SeqCst) {
            "已打断".to_string()
        } else if !stderr.is_empty() {
            stderr
        } else {
            "Claude 常驻进程意外退出".to_string()
        };
        state.finish_turn(false, Some(msg)).await;
    }
}

async fn handle_control_request(state: &ClaudeState, channel: &Arc<NdjsonChannel>, msg: &Value) {
    let Some(parsed) = parse_control_approval(msg) else {
        if let Some(rid) = msg.get("request_id").and_then(Value::as_str) {
            let _ = channel
                .send(&build_control_error(rid, "客户端未实现该控制请求"))
                .await;
        }
        return;
    };
    if *state.permission.lock().await == PermissionMode::Auto {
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
    state.approvals.lock().await.insert(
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
