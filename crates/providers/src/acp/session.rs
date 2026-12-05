//! ACP `DriverSession` 实现：后台预热、轮次执行、交互式审批回包与原生打断。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::debug;

use crate::acp::AcpAdapter;
use crate::acp::conn::AcpState;
use crate::acp::map::permission_outcome;
use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionLaunchSpec};

const COMPACT_PROMPT: &str =
    "请用简洁中文总结截至目前的对话目标、已完成的改动、关键约束与下一步计划，便于继续后续工作。";

/// 对外暴露的 ACP 常驻会话句柄。
pub(crate) struct AcpSession<A: AcpAdapter> {
    state: Arc<AcpState<A>>,
}

impl<A: AcpAdapter> AcpSession<A> {
    pub(crate) fn open(
        adapter: Arc<A>,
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
        let state = Arc::new(AcpState {
            adapter,
            cwd: spec.cwd,
            env: spec.env,
            mcp_servers: spec.mcp_servers,
            events,
            external_id: Mutex::new(external_id),
            desired_model: Mutex::new(spec.model),
            permission: Mutex::new(spec.permission),
            conn: Mutex::new(None),
            approvals: Mutex::new(HashMap::new()),
            turn_active: AtomicBool::new(false),
            forward_updates: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
        });

        // 后台静默预热常驻进程，让用户在输入首句期间就完成握手与会话就绪。
        let warm = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(err) = warm.ensure_ready().await {
                debug!("ACP 后台预热未就绪，将在首轮发送时重试: {err}");
            }
        });

        Ok((Self { state }, rx))
    }
}

#[async_trait]
impl<A: AcpAdapter> DriverSession for AcpSession<A> {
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
        let prompt_text = text.to_string();
        tokio::spawn(async move {
            run_turn(state, prompt_text).await;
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
        let outcome = permission_outcome(
            decision,
            pending.allow_option_id.as_deref(),
            pending.deny_option_id.as_deref(),
        );
        pending.rpc.reply_ok(pending.rpc_id, outcome).await
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        if !self.state.turn_active.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.state.cancelled.store(true, Ordering::SeqCst);
        self.state.cancel_pending_approvals().await;
        let conn = self.state.conn.lock().await.clone();
        if let Some(live) = conn
            && !live.rpc.is_closed()
        {
            let _ = live
                .rpc
                .notify("session/cancel", json!({ "sessionId": live.session_id }))
                .await;
        }
        Ok(())
    }

    async fn set_model(&self, model: &str) -> Result<(), ProviderError> {
        *self.state.desired_model.lock().await = model.to_string();
        if !self.state.turn_active.load(Ordering::SeqCst)
            && let Some(live) = self.state.conn.lock().await.clone()
            && !live.rpc.is_closed()
        {
            self.state.sync_model(&live).await;
        }
        Ok(())
    }

    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError> {
        *self.state.permission.lock().await = permission;
        Ok(())
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        self.send_turn(COMPACT_PROMPT).await
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        self.state.stopped.store(true, Ordering::SeqCst);
        self.state.cancelled.store(true, Ordering::SeqCst);
        self.state.forward_updates.store(false, Ordering::SeqCst);
        self.state.cancel_pending_approvals().await;
        if let Some(live) = self.state.conn.lock().await.take() {
            live.rpc.shutdown().await;
        }
        Ok(())
    }
}

async fn run_turn<A: AcpAdapter>(state: Arc<AcpState<A>>, prompt_text: String) {
    let outcome = execute_turn(&state, &prompt_text).await;
    state.forward_updates.store(false, Ordering::SeqCst);
    state.cancel_pending_approvals().await;
    // 先释放轮次锁再发出 TurnFinished，保证队列下一轮或紧接连发零竞态。
    state.turn_active.store(false, Ordering::SeqCst);

    let (ok, error) = match outcome {
        Ok(stop_reason) if stop_reason == "cancelled" || state.cancelled.load(Ordering::SeqCst) => {
            (false, Some("已打断".to_string()))
        }
        Ok(_) => (true, None),
        Err(_) if state.cancelled.load(Ordering::SeqCst) => (false, Some("已打断".to_string())),
        Err(err) => (false, Some(err.to_string())),
    };
    let _ = state.events.send(DriverEvent::TurnFinished { ok, error });
}

async fn execute_turn<A: AcpAdapter>(
    state: &Arc<AcpState<A>>,
    prompt_text: &str,
) -> Result<String, ProviderError> {
    let live = state.ensure_ready().await?;
    if state.cancelled.load(Ordering::SeqCst) {
        return Ok("cancelled".into());
    }
    state.sync_model(&live).await;
    state.forward_updates.store(true, Ordering::SeqCst);

    let res = live
        .rpc
        .call(
            "session/prompt",
            json!({
                "sessionId": live.session_id,
                "prompt": [{ "type": "text", "text": prompt_text }],
            }),
            None,
        )
        .await?;
    Ok(res
        .get("stopReason")
        .and_then(Value::as_str)
        .unwrap_or("end_turn")
        .to_string())
}
