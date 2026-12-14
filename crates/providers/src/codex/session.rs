//! Codex `DriverSession` 实现：后台预热、轮次执行、图片与推理强度透传、提问/审批回包与原生打断。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ErrorCode, ErrorPayload, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::debug;

use crate::codex::conn::CodexState;
use crate::codex::map::{approval_policy, approval_reply, build_turn_input, sandbox_policy};
use crate::codex::stream::CodexTurnStream;
use crate::codex::usage::CodexUsageTracker;
use crate::process::redact_mcp_secrets;
use crate::session_kit::{ConnSlot, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags, trim_non_empty};
use crate::traits::{
    DriverEvent, DriverProcessStatus, DriverSession, ProviderError, SessionLaunchSpec, TurnInput,
};

const TURN_START_TIMEOUT: Duration = Duration::from_secs(20);

pub(crate) struct CodexSession {
    state: Arc<CodexState>,
}

impl CodexSession {
    pub(crate) fn open(
        bin: PathBuf,
        spec: SessionLaunchSpec,
    ) -> Result<(Self, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let (events, rx) = mpsc::unbounded_channel();
        let auto_compact_tokens =
            crate::auto_compact::parse_codex_launch_auto_compact(spec.auto_compact.as_deref());
        let state = Arc::new(CodexState {
            bin,
            cwd: spec.cwd,
            mcp_servers: spec.mcp_servers,
            auto_compact_tokens,
            system_prompt: trim_non_empty(spec.system_prompt.as_deref()),
            events,
            external_id: Mutex::new(trim_non_empty(spec.external_id.as_deref())),
            model: Mutex::new(spec.model),
            effort: Mutex::new(spec.effort),
            permission: Mutex::new(spec.permission),
            conn: ConnSlot::default(),
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            questions: PendingMap::default(),
            active_turn_id: Mutex::new(None),
            start_gate: Mutex::new(()),
            usage_tracker: Mutex::new(CodexUsageTracker::default()),
            turn_stream: Mutex::new(CodexTurnStream::default()),
            flags: TurnFlags::default(),
            compacting: AtomicBool::new(false),
        });

        let warm = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(err) = warm.ensure_ready().await {
                debug!("Codex 后台预热未就绪，将在首轮发送时重试: {err}");
            }
        });
        Ok((Self { state }, rx))
    }

    async fn begin_turn_state(&self, compacting: bool) -> Result<(), ProviderError> {
        self.state.flags.try_begin_turn()?;
        self.state.compacting.store(compacting, Ordering::SeqCst);
        self.state.turn_stream.lock().await.reset();
        self.state.usage_tracker.lock().await.begin_turn();
        Ok(())
    }
}

#[async_trait]
impl DriverSession for CodexSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        self.begin_turn_state(false).await?;
        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            if let Err(err) = start_turn(&state, &input).await {
                let cancelled = state.flags.is_cancelled();
                let error = (!cancelled).then(|| {
                    let detail = redact_mcp_secrets(&err.to_string(), &state.mcp_servers);
                    ErrorPayload::new(ErrorCode::TurnFailed, detail)
                });
                state.finish_turn(false, cancelled, error).await;
            }
        });
        Ok(())
    }

    async fn steer(&self, input: &TurnInput) -> Result<(), ProviderError> {
        let state = &self.state;
        let conn = state.conn.get().await;
        let current = state.active_turn_id.lock().await.clone();
        let (Some(live), Some(turn_id)) = (conn, current) else {
            return Err(ProviderError::Unsupported("尚无可插话的原生轮次".into()));
        };
        if !state.flags.is_active_uncancelled() || state.compacting.load(Ordering::SeqCst) {
            return Err(ProviderError::Unsupported("当前轮次不接收插话".into()));
        }
        let params = json!({
            "threadId": live.thread_id,
            "expectedTurnId": turn_id,
            "input": build_turn_input(input),
        });
        let result = live
            .rpc
            .call("turn/steer", params, Some(Duration::from_secs(5)))
            .await?;
        if result.get("turnId").and_then(Value::as_str) != Some(turn_id.as_str()) {
            return Err(ProviderError::Process(
                "插话回执与当前轮次不符，未自动重发".into(),
            ));
        }
        Ok(())
    }

    async fn respond_approval(
        &self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), ProviderError> {
        let pending = self
            .state
            .approvals
            .take(approval_id, "未找到待处理的审批请求")
            .await?;
        pending
            .rpc
            .reply_ok(pending.rpc_id, approval_reply(decision))
            .await
    }

    async fn respond_question(&self, question_id: &str, answer: &str) -> Result<(), ProviderError> {
        let pending = self
            .state
            .questions
            .take(question_id, "未找到待回答的提问")
            .await?;
        let mut answers = serde_json::Map::new();
        for (key, value) in crate::question::decode_answers_by_key(&pending.question_keys, answer) {
            answers.insert(key, json!({ "answers": [value] }));
        }
        pending
            .rpc
            .reply_ok(pending.rpc_id, json!({ "answers": answers }))
            .await
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        if !self.state.flags.mark_cancelled() {
            return Ok(());
        }
        self.state.cancel_pending_requests().await;
        if self.state.compacting.load(Ordering::SeqCst) {
            self.state.finish_turn(false, true, None).await;
            return Ok(());
        }
        let conn = self.state.conn.get_alive().await;
        let turn_id = self.state.active_turn_id.lock().await.clone();
        if let (Some(live), Some(turn_id)) = (conn, turn_id) {
            let children = live.rpc.turn_children().await;
            if live
                .rpc
                .call(
                    "turn/interrupt",
                    json!({ "threadId": live.thread_id, "turnId": turn_id }),
                    Some(Duration::from_secs(5)),
                )
                .await
                .is_err()
            {
                self.state.finish_turn(false, true, None).await;
            }
            if let Some(children) = children {
                children.reap().await;
            }
        }
        Ok(())
    }

    async fn set_model(
        &self,
        model: &str,
        effort: Option<&str>,
        _fast: bool,
        _thinking: bool,
        _context_tier: Option<&str>,
    ) -> Result<(), ProviderError> {
        *self.state.model.lock().await = model.to_string();
        *self.state.effort.lock().await = effort.map(str::to_string);
        Ok(())
    }

    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError> {
        *self.state.permission.lock().await = permission;
        Ok(())
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        self.begin_turn_state(true).await?;
        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            let live = match state.ensure_ready().await {
                Ok(live) => live,
                Err(err) => {
                    let detail = redact_mcp_secrets(&err.to_string(), &state.mcp_servers);
                    let error = ErrorPayload::new(ErrorCode::ProviderUnavailable, detail);
                    state.finish_turn(false, false, Some(error)).await;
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
                let detail = redact_mcp_secrets(&err.to_string(), &state.mcp_servers);
                let error = ErrorPayload::new(ErrorCode::TurnFailed, detail);
                state.finish_turn(false, false, Some(error)).await;
            }
        });
        Ok(())
    }

    async fn process_status(&self) -> DriverProcessStatus {
        self.state.conn.process_status().await
    }

    async fn warm_up(&self) -> Result<(), ProviderError> {
        self.state.ensure_ready().await?;
        Ok(())
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        self.state.flags.mark_stopped();
        let _ =
            tokio::time::timeout(STOP_DRAIN_TIMEOUT, self.state.cancel_pending_requests()).await;
        self.state.conn.shutdown().await;
        Ok(())
    }
}

async fn start_turn(state: &Arc<CodexState>, input: &TurnInput) -> Result<(), ProviderError> {
    let live = state.ensure_ready().await?;
    live.rpc.begin_turn().await;
    if state.flags.is_cancelled() {
        return Err(ProviderError::Process("已打断".into()));
    }
    let model = state.model.lock().await.clone();
    let effort = state.effort.lock().await.clone();
    let policy = approval_policy(*state.permission.lock().await);
    let mut params = json!({
        "threadId": live.thread_id,
        "input": build_turn_input(input),
        "approvalPolicy": policy,
        "sandboxPolicy": sandbox_policy(),
    });
    if !model.trim().is_empty() && model != "default" {
        params["model"] = Value::String(model);
    }
    if let Some(eff) = effort.filter(|e| !e.trim().is_empty()) {
        params["effort"] = Value::String(eff);
    }
    // JSON-RPC 回包和推送由两个任务处理；先绑定真正的轮次，再放行已排队的推送。
    let start = state.start_gate.lock().await;
    let res = live
        .rpc
        .call("turn/start", params, Some(TURN_START_TIMEOUT))
        .await?;
    let tid = res
        .pointer("/turn/id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ProviderError::Process("Codex turn/start 未返回 turn.id".into()))?;
    if state.flags.is_active() {
        *state.active_turn_id.lock().await = Some(tid.to_string());
        drop(start);
        // 若在 `turn/start` 往返期间用户已触发打断，拿到 turnId 后立刻补发原生打断。
        if state.flags.is_cancelled() && !live.rpc.is_closed() {
            let _ = live
                .rpc
                .call(
                    "turn/interrupt",
                    json!({ "threadId": live.thread_id, "turnId": tid }),
                    Some(Duration::from_secs(5)),
                )
                .await;
        }
    }
    Ok(())
}
