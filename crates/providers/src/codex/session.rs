//! Codex `DriverSession` 实现：后台预热、轮次执行、图片与推理强度透传、提问/审批回包与原生打断。

use std::collections::HashMap;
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
use crate::codex::usage::CodexUsageTracker;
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
        let auto_compact_tokens =
            crate::auto_compact::parse_codex_launch_auto_compact(spec.auto_compact.as_deref());
        if auto_compact_tokens.is_none()
            && spec
                .auto_compact
                .as_deref()
                .is_some_and(|s| s.trim().ends_with('%'))
        {
            debug!("Codex 上下文窗口未知，自动压缩百分比暂回退原生默认");
        }
        let system_prompt = spec
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let state = Arc::new(CodexState {
            bin,
            scope: spec.scope,
            cwd: spec.cwd,
            mcp_servers: spec.mcp_servers,
            auto_compact_tokens,
            system_prompt,
            events,
            external_id: Mutex::new(external_id),
            model: Mutex::new(spec.model),
            effort: Mutex::new(spec.effort),
            permission: Mutex::new(spec.permission),
            conn: Mutex::new(None),
            ready_gate: Mutex::new(()),
            approvals: Mutex::new(HashMap::new()),
            questions: Mutex::new(HashMap::new()),
            active_turn_id: Mutex::new(None),
            start_gate: Mutex::new(()),
            usage_tracker: Mutex::new(CodexUsageTracker::default()),
            turn_active: AtomicBool::new(false),
            compacting: AtomicBool::new(false),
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
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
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
        self.state.compacting.store(false, Ordering::SeqCst);
        self.state.usage_tracker.lock().await.begin_turn();

        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            if let Err(err) = start_turn(&state, &input).await {
                let cancelled = state.cancelled.load(Ordering::SeqCst);
                let error =
                    (!cancelled).then(|| ErrorPayload::new(ErrorCode::TurnFailed, err.to_string()));
                state.finish_turn(false, cancelled, error).await;
            }
        });
        Ok(())
    }

    async fn steer(&self, input: &TurnInput) -> Result<(), ProviderError> {
        let state = &self.state;
        let conn = state.conn.lock().await.clone();
        let current = state.active_turn_id.lock().await.clone();
        let (Some(live), Some(turn_id)) = (conn, current) else {
            return Err(ProviderError::Unsupported("尚无可插话的原生轮次".into()));
        };
        if !state.turn_active.load(Ordering::SeqCst)
            || state.cancelled.load(Ordering::SeqCst)
            || state.compacting.load(Ordering::SeqCst)
        {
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

    async fn respond_question(&self, question_id: &str, answer: &str) -> Result<(), ProviderError> {
        let pending = self.state.questions.lock().await.remove(question_id);
        let Some(pending) = pending else {
            return Err(ProviderError::InvalidInput(format!(
                "未找到待回答的提问: {question_id}"
            )));
        };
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
        if !self.state.turn_active.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.state.cancelled.store(true, Ordering::SeqCst);
        self.state.cancel_pending_requests().await;
        if self.state.compacting.load(Ordering::SeqCst) {
            self.state.finish_turn(false, true, None).await;
            return Ok(());
        }
        let conn = self.state.conn.lock().await.clone();
        let turn_id = self.state.active_turn_id.lock().await.clone();
        if let (Some(live), Some(turn_id)) = (conn, turn_id)
            && !live.rpc.is_closed()
        {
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
        self.state.compacting.store(true, Ordering::SeqCst);
        self.state.usage_tracker.lock().await.begin_turn();

        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            let live = match state.ensure_ready().await {
                Ok(live) => live,
                Err(err) => {
                    let error = ErrorPayload::new(ErrorCode::ProviderUnavailable, err.to_string());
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
                let error = ErrorPayload::new(ErrorCode::TurnFailed, err.to_string());
                state.finish_turn(false, false, Some(error)).await;
            }
        });
        Ok(())
    }

    async fn process_status(&self) -> DriverProcessStatus {
        let guard = self.state.conn.lock().await;
        match guard.as_ref() {
            Some(live) if !live.rpc.is_closed() => DriverProcessStatus {
                alive: true,
                pid: live.rpc.pid(),
            },
            _ => DriverProcessStatus {
                alive: false,
                pid: None,
            },
        }
    }

    async fn warm_up(&self) -> Result<(), ProviderError> {
        self.state.ensure_ready().await?;
        Ok(())
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        self.state.stopped.store(true, Ordering::SeqCst);
        self.state.cancelled.store(true, Ordering::SeqCst);
        let _ = tokio::time::timeout(
            Duration::from_millis(300),
            self.state.cancel_pending_requests(),
        )
        .await;
        let live = self.state.conn.lock().await.take();
        if let Some(live) = live {
            live.rpc.shutdown().await;
        }
        Ok(())
    }
}

async fn start_turn(state: &Arc<CodexState>, input: &TurnInput) -> Result<(), ProviderError> {
    let live = state.ensure_ready().await?;
    live.rpc.begin_turn().await;
    if state.cancelled.load(Ordering::SeqCst) {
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
    if state.turn_active.load(Ordering::SeqCst) {
        *state.active_turn_id.lock().await = Some(tid.to_string());
        drop(start);
        // 若在 `turn/start` 往返期间用户已触发打断，拿到 turnId 后立刻补发原生打断。
        if state.cancelled.load(Ordering::SeqCst) && !live.rpc.is_closed() {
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
