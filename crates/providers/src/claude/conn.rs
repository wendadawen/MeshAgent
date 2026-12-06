//! Claude Code 常驻进程连接管理、参数拼装与入站流分派。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mesh_protocol::{
    ApprovalDecision, ErrorCode, ErrorPayload, ExternalMcpServer, PermissionMode, TurnUsage,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::warn;
use uuid::Uuid;

use crate::claude::control::{
    build_control_error, build_control_request, build_permission_response, claude_permission_mode,
    encode_mcp_config, parse_control_approval, parse_control_question,
};
use crate::claude::map::ClaudeTurnParser;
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
    pub prompt_key: String,
    pub input: Value,
}

pub(super) struct ClaudeState {
    pub bin: PathBuf,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub mcp_servers: Vec<ExternalMcpServer>,
    pub events: mpsc::UnboundedSender<DriverEvent>,
    pub external_id: Mutex<Option<String>>,
    pub model: Mutex<String>,
    pub effort: Mutex<Option<String>>,
    /// 当前存活进程实际启动时使用的 `--effort`，用于检测运行中修改强度后在下一轮自动重启生效。
    pub applied_effort: Mutex<Option<String>>,
    pub permission: Mutex<PermissionMode>,
    pub channel: Mutex<Option<Arc<NdjsonChannel>>>,
    pub approvals: Mutex<HashMap<String, PendingApproval>>,
    pub questions: Mutex<HashMap<String, PendingQuestion>>,
    pub parser: Mutex<ClaudeTurnParser>,
    pub turn_active: AtomicBool,
    pub cancelled: AtomicBool,
    pub stopped: AtomicBool,
}

impl ClaudeState {
    pub(super) async fn ensure_channel(
        self: &Arc<Self>,
    ) -> Result<Arc<NdjsonChannel>, ProviderError> {
        let mut guard = self.channel.lock().await;
        if self.stopped.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        let desired_effort = self.effort.lock().await.clone();
        if let Some(existing) = guard.as_ref()
            && !existing.is_closed()
        {
            if *self.applied_effort.lock().await == desired_effort {
                return Ok(Arc::clone(existing));
            }
            if let Some(old) = guard.take() {
                old.shutdown().await;
            }
        }

        let saved_id = self.external_id.lock().await.clone();
        let desired_model = self.model.lock().await.clone();
        let desired_perm = *self.permission.lock().await;
        let args = build_claude_args(
            saved_id.as_deref(),
            &desired_model,
            desired_effort.as_deref(),
            desired_perm,
            &self.mcp_servers,
        );
        let (channel, rx) = NdjsonChannel::spawn(&self.bin, &args, &self.cwd, &self.env)?;
        let channel = Arc::new(channel);

        let init_frame = build_control_request(
            &Uuid::new_v4().to_string(),
            json!({ "subtype": "initialize" }),
        );
        if let Err(err) = channel.send(&init_frame).await {
            channel.shutdown().await;
            return Err(err);
        }

        *self.applied_effort.lock().await = desired_effort;
        *guard = Some(Arc::clone(&channel));
        let _ = self
            .events
            .send(DriverEvent::ProcessStateChanged { alive: true });
        let state_loop = Arc::clone(self);
        let ch_loop = Arc::clone(&channel);
        tokio::spawn(async move {
            pump_claude(state_loop, ch_loop, rx).await;
        });
        Ok(channel)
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

fn build_claude_args(
    resume_id: Option<&str>,
    model: &str,
    effort: Option<&str>,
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
        // 显式关闭 Bash 沙箱，避免用户本机配置开启后与其余三家行为不一致。
        "--settings".to_string(),
        r#"{"sandbox":{"enabled":false}}"#.to_string(),
    ];
    if let Some(id) = resume_id.filter(|id| !id.is_empty()) {
        args.push("--resume".to_string());
        args.push(id.to_string());
    }
    if !model.trim().is_empty() && model != "default" {
        args.push("--model".to_string());
        args.push(model.trim().to_string());
    }
    if let Some(eff) = effort.filter(|e| !e.trim().is_empty()) {
        args.push("--effort".to_string());
        args.push(eff.trim().to_string());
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
        if let Some((ok, err, usage)) = finish {
            let cancelled = state.cancelled.load(Ordering::SeqCst);
            let error = err
                .filter(|_| !cancelled)
                .map(|detail| ErrorPayload::new(ErrorCode::TurnFailed, detail));
            state
                .finish_turn(ok && !cancelled, cancelled, error, usage)
                .await;
        }
    }

    let stderr = channel.stderr_snapshot().await;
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

async fn handle_control_request(state: &ClaudeState, channel: &Arc<NdjsonChannel>, msg: &Value) {
    if let Some(parsed_q) = parse_control_question(msg) {
        let question_id = Uuid::new_v4().to_string();
        state.questions.lock().await.insert(
            question_id.clone(),
            PendingQuestion {
                channel: Arc::clone(channel),
                request_id: parsed_q.request_id,
                prompt_key: parsed_q.prompt.clone(),
                input: parsed_q.input,
            },
        );
        let _ = state.events.send(DriverEvent::QuestionRequested {
            question_id,
            prompt: parsed_q.prompt,
            options: parsed_q.options,
        });
        return;
    }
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
