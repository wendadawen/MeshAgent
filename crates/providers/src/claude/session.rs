//! Claude Code 常驻双向 `stream-json` 会话实现（复用 `stdio::ndjson`）。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ExternalMcpServer, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::warn;

use crate::claude::map::{ClaudeTurnParser, encode_mcp_config};
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionLaunchSpec};

struct LiveClaude {
    channel: Arc<NdjsonChannel>,
    model: String,
    permission: PermissionMode,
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
    conn: Mutex<Option<Arc<LiveClaude>>>,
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
            conn: Mutex::new(None),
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
        let mut guard = self.conn.lock().await;
        if self.stopped.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        let desired_model = self.model.lock().await.clone();
        let desired_perm = *self.permission.lock().await;

        if let Some(existing) = guard.as_ref()
            && !existing.channel.is_closed()
            && existing.model == desired_model
            && existing.permission == desired_perm
        {
            return Ok(Arc::clone(&existing.channel));
        }

        if let Some(old) = guard.take() {
            old.channel.shutdown().await;
        }

        let saved_id = self.external_id.lock().await.clone();
        let args = build_claude_args(
            saved_id.as_deref(),
            &desired_model,
            desired_perm,
            &self.mcp_servers,
        );
        let (channel, rx) = NdjsonChannel::spawn(&self.bin, &args, &self.cwd, &self.env)?;
        let channel = Arc::new(channel);
        let live = Arc::new(LiveClaude {
            channel: Arc::clone(&channel),
            model: desired_model,
            permission: desired_perm,
        });
        *guard = Some(live);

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
        let _ = self.events.send(DriverEvent::TurnFinished { ok, error });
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
        _approval_id: &str,
        _decision: ApprovalDecision,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::Unsupported(
            "当前 Claude 双向流式模式未启用交互式审批回调，请使用自动权限模式".into(),
        ))
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        if !self.state.turn_active.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.state.cancelled.store(true, Ordering::SeqCst);
        if let Some(live) = self.state.conn.lock().await.take() {
            live.channel.shutdown().await;
        }
        self.state
            .finish_turn(false, Some("已打断".to_string()))
            .await;
        Ok(())
    }

    async fn set_model(&self, model: &str) -> Result<(), ProviderError> {
        *self.state.model.lock().await = model.to_string();
        Ok(())
    }

    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError> {
        *self.state.permission.lock().await = permission;
        Ok(())
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        self.send_turn("/compact").await
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        self.state.stopped.store(true, Ordering::SeqCst);
        self.state.cancelled.store(true, Ordering::SeqCst);
        if let Some(live) = self.state.conn.lock().await.take() {
            live.channel.shutdown().await;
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
    ];
    if let Some(id) = resume_id.filter(|id| !id.is_empty()) {
        args.push("--resume".to_string());
        args.push(id.to_string());
    }
    if !model.trim().is_empty() && model != "default" {
        args.push("--model".to_string());
        args.push(model.trim().to_string());
    }
    match permission {
        PermissionMode::Auto => args.push("--dangerously-skip-permissions".to_string()),
        PermissionMode::Ask => {
            args.push("--permission-mode".to_string());
            args.push("default".to_string());
        }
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
