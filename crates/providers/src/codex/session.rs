//! Codex `DriverSession` 实现：后台预热、轮次执行、原生打断与上下文压缩。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::debug;

use crate::codex::conn::CodexState;
use crate::codex::map::{approval_policy, approval_reply};
use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionLaunchSpec};

const TURN_START_TIMEOUT: Duration = Duration::from_secs(20);

pub(crate) struct CodexSession {
    state: Arc<CodexState>,
}

impl CodexSession {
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
        let (events, rx) = mpsc::unbounded_channel();
        if let Some(id) = &external_id {
            let _ = events.send(DriverEvent::ExternalId {
                external_id: id.clone(),
            });
        }
        let state = Arc::new(CodexState {
            bin,
            cwd: spec.cwd,
            env: spec.env,
            events,
            external_id: Mutex::new(external_id),
            model: Mutex::new(spec.model),
            permission: Mutex::new(spec.permission),
            conn: Mutex::new(None),
            approvals: Mutex::new(HashMap::new()),
            active_turn_id: Mutex::new(None),
            turn_active: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
        });

        let warm = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(err) = warm.ensure_ready().await {
                debug!("Codex 后台预热未就绪，将在首轮发送时重试: {err}");
            }
        });
        Ok((Self { state }, rx))
    }
}

#[async_trait]
impl DriverSession for CodexSession {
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

        let state = Arc::clone(&self.state);
        let prompt = text.to_string();
        tokio::spawn(async move {
            if let Err(err) = start_turn(&state, &prompt).await {
                let msg = if state.cancelled.load(Ordering::SeqCst) {
                    "已打断".to_string()
                } else {
                    err.to_string()
                };
                state.finish_turn(false, Some(msg)).await;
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
        pending
            .rpc
            .reply_ok(pending.rpc_id, approval_reply(pending.style, decision))
            .await
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        if !self.state.turn_active.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.state.cancelled.store(true, Ordering::SeqCst);
        self.state.cancel_pending_approvals().await;
        let conn = self.state.conn.lock().await.clone();
        let turn_id = self.state.active_turn_id.lock().await.clone();
        if let (Some(live), Some(turn_id)) = (conn, turn_id)
            && !live.rpc.is_closed()
        {
            let _ = live
                .rpc
                .call(
                    "turn/interrupt",
                    json!({ "threadId": live.thread_id, "turnId": turn_id }),
                    Some(Duration::from_secs(5)),
                )
                .await;
        }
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

        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            let live = match state.ensure_ready().await {
                Ok(live) => live,
                Err(err) => {
                    state.finish_turn(false, Some(err.to_string())).await;
                    return;
                }
            };
            if let Err(err) = live
                .rpc
                .call(
                    "thread/compact/start",
                    json!({ "threadId": live.thread_id }),
                    Some(TURN_START_TIMEOUT),
                )
                .await
            {
                state.finish_turn(false, Some(err.to_string())).await;
            }
        });
        Ok(())
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        self.state.stopped.store(true, Ordering::SeqCst);
        self.state.cancelled.store(true, Ordering::SeqCst);
        self.state.cancel_pending_approvals().await;
        if let Some(live) = self.state.conn.lock().await.take() {
            live.rpc.shutdown().await;
        }
        Ok(())
    }
}

async fn start_turn(state: &Arc<CodexState>, prompt: &str) -> Result<(), ProviderError> {
    let live = state.ensure_ready().await?;
    if state.cancelled.load(Ordering::SeqCst) {
        return Err(ProviderError::Process("已打断".into()));
    }
    let model = state.model.lock().await.clone();
    let policy = approval_policy(*state.permission.lock().await);
    let mut params = json!({
        "threadId": live.thread_id,
        "input": [{ "type": "text", "text": prompt }],
        "approvalPolicy": policy,
    });
    if !model.trim().is_empty() && model != "default" {
        params["model"] = Value::String(model);
    }
    let res = live
        .rpc
        .call("turn/start", params, Some(TURN_START_TIMEOUT))
        .await?;
    if let Some(tid) = res
        .get("turn")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
    {
        *state.active_turn_id.lock().await = Some(tid.to_string());
    }
    Ok(())
}
