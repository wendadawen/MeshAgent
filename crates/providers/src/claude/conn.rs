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
    build_control_error, build_control_request, build_permission_response, claude_permission_mode,
    encode_mcp_config, parse_control_approval, parse_control_question,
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
        let channel = match self
            .spawn_and_init(
                saved_id.as_deref(),
                &desired_model,
                desired_effort.as_deref(),
                desired_perm,
            )
            .await
        {
            Ok(ch) => ch,
            Err(err) if saved_id.is_some() && !self.stopped.load(Ordering::SeqCst) => {
                // 旧 `--resume` 会话记录失效/被清理时自动清空 external_id 并回退新建会话，避免永久瘫痪。
                *self.external_id.lock().await = None;
                let _ = self.events.send(DriverEvent::SessionReset {
                    reason: format!("Claude 续聊失败，已自动回退新建会话: {err}"),
                });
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
    ) -> Result<Arc<NdjsonChannel>, ProviderError> {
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
        );
        let cmd = self.scope.agent(
            &self.bin,
            &self.cwd,
            mesh_protocol::ProviderKind::Claude,
            resume_id,
        );
        let (channel, rx) = NdjsonChannel::session(cmd, &args, &self.cwd, &self.env)?;
        let channel = Arc::new(channel);
        let state_loop = Arc::clone(self);
        let ch_loop = Arc::clone(&channel);
        tokio::spawn(async move {
            pump_claude(state_loop, ch_loop, rx, mcp_file).await;
        });
        if let Err(err) = self
            .send_control(&channel, json!({ "subtype": "initialize" }))
            .await
        {
            channel.shutdown().await;
            return Err(err);
        }
        Ok(channel)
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

fn build_claude_args(
    resume_id: Option<&str>,
    model: &str,
    effort: Option<&str>,
    permission: PermissionMode,
    mcp_config_path: Option<&str>,
    auto_compact_tokens: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        "--input-format=stream-json".to_string(),
        "--output-format=stream-json".to_string(),
        "--verbose".to_string(),
        "--include-partial-messages".to_string(),
        "--permission-prompts=host".to_string(),
        // 本地 stream-json 宿主通过 stdio 接收 can_use_tool 回调。
        "--permission-prompt-tool=stdio".to_string(),
        "--allow-dangerously-skip-permissions".to_string(),
        "--permission-mode".to_string(),
        claude_permission_mode(permission).to_string(),
        // 显式关闭 Bash 沙箱，避免用户本机配置开启后与其余三家行为不一致。
        "--settings".to_string(),
        r#"{"sandbox":{"enabled":false}}"#.to_string(),
    ];
    if let Some(limit) = auto_compact_tokens.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--autocompact".to_string());
        args.push(limit.to_string());
    }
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
    if let Some(mcp_path) = mcp_config_path.filter(|p| !p.is_empty()) {
        args.push("--mcp-config".to_string());
        args.push(mcp_path.to_string());
    }
    args
}

async fn pump_claude(
    state: Arc<ClaudeState>,
    channel: Arc<NdjsonChannel>,
    mut rx: mpsc::Receiver<Value>,
    _mcp_file: Option<PrivateTempFile>,
) {
    while let Some(msg) = rx.recv().await {
        match msg.get("type").and_then(Value::as_str) {
            Some("control_request") => {
                handle_control_request(&state, &channel, &msg).await;
                continue;
            }
            Some("control_response") => {
                resolve_control_response(&state, &msg).await;
                continue;
            }
            _ => {}
        }
        if msg.get("rate_limits").is_some() || msg.get("rate_limit_info").is_some() {
            state.quota_cache.record_msg(&msg);
        }
        let (events, finish) = state.parser.lock().await.push(&msg);
        let mut receiver_closed = false;
        for event in events {
            if let DriverEvent::ExternalId { external_id } = &event {
                *state.external_id.lock().await = Some(external_id.clone());
            }
            if matches!(event, DriverEvent::ToolStarted { .. })
                && state.turn_active.load(Ordering::SeqCst)
                && !state.cancelled.load(Ordering::SeqCst)
            {
                channel.observe_tool_start().await;
            }
            if state.events.send(event).is_err() {
                receiver_closed = true;
                break;
            }
        }
        if receiver_closed {
            channel.shutdown().await;
            break;
        }
        if let Some((ok, err, usage)) = finish {
            let cancelled = state.cancelled.load(Ordering::SeqCst);
            let error = err.filter(|_| !cancelled).map(result_error);
            state
                .finish_turn(ok && !cancelled, cancelled, error, usage)
                .await;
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

async fn resolve_control_response(state: &ClaudeState, msg: &Value) {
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
    let Some((_, waiter)) = state.control_waiters.lock().await.remove(req_id) else {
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

fn result_error(detail: String) -> ErrorPayload {
    let lower = detail.to_ascii_lowercase();
    let connection = lower.starts_with("api error:")
        && [
            "stream error",
            "unexpected eof",
            "connection closed",
            "connection reset",
            "proxy_error",
            "network error",
        ]
        .iter()
        .any(|reason| lower.contains(reason));
    let code = if connection {
        ErrorCode::AgentConnection
    } else {
        ErrorCode::TurnFailed
    };
    ErrorPayload::new(code, detail)
}

async fn handle_control_request(state: &ClaudeState, channel: &Arc<NdjsonChannel>, msg: &Value) {
    if let Some(parsed_q) = parse_control_question(msg) {
        let question_id = Uuid::new_v4().to_string();
        state.questions.lock().await.insert(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_tool_permissions_to_stdio_in_both_modes() {
        for mode in [PermissionMode::Auto, PermissionMode::Ask] {
            let args = build_claude_args(None, "sonnet", None, mode, None, None);
            assert!(args.iter().any(|arg| arg == "--permission-prompts=host"));
            assert!(
                args.iter()
                    .any(|arg| arg == "--permission-prompt-tool=stdio")
            );
            assert!(
                args.windows(2)
                    .any(|pair| pair == ["--permission-mode", "default"])
            );
        }
    }

    #[test]
    fn distinguishes_api_connection_loss_from_other_turn_errors() {
        assert_eq!(
            result_error("API Error: Stream error: unexpected EOF during chunk size line".into())
                .code,
            ErrorCode::AgentConnection
        );
        assert_eq!(
            result_error("API Error: authentication failed".into()).code,
            ErrorCode::TurnFailed
        );
    }
}
