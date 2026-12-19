//! Codex `DriverSession` 实现：后台预热、轮次执行、图片与推理强度透传、提问/审批回包与原生打断。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ErrorCode, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::debug;

use crate::codex::conn::{CodexState, LiveCodex};
use crate::codex::elicitation::reply_for_decision;
use crate::codex::map::{approval_policy, build_turn_input, sandbox_policy};
use crate::codex::quota::CodexQuotaCache;
use crate::codex::stream::CodexTurnStream;
use crate::codex::usage::CodexUsageTracker;
use crate::process::redact_mcp_secrets;
use crate::session_kit::{
    ConnSlot, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags, redacted_error, trim_non_empty,
};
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
        quota_cache: Arc<CodexQuotaCache>,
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
            fast: Mutex::new(spec.fast),
            permission: Mutex::new(spec.permission),
            conn: ConnSlot::default(),
            ready_gate: Mutex::new(()),
            settings_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            questions: PendingMap::default(),
            active_turn_id: Mutex::new(None),
            start_gate: Mutex::new(None),
            usage_tracker: Mutex::new(CodexUsageTracker::default()),
            turn_stream: Mutex::new(CodexTurnStream::default()),
            quota_cache,
            flags: TurnFlags::default(),
            compacting: AtomicBool::new(false),
        });

        let warm = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(err) = warm.ensure_ready().await {
                debug!(
                    "Codex 后台预热未就绪，将在首轮发送时重试: {}",
                    redact_mcp_secrets(&err.to_string(), &warm.mcp_servers)
                );
            }
        });
        Ok((Self { state }, rx))
    }

    async fn begin_turn_state(&self, compacting: bool) -> Result<u64, ProviderError> {
        let _gate = self.state.start_gate.lock().await;
        // 在发布轮号前设置类型，避免打断已看见新轮却仍按普通对话处理压缩。
        if !self.state.flags.is_active() {
            self.state.compacting.store(compacting, Ordering::SeqCst);
        }
        let turn_gen = self.state.flags.try_begin_turn()?;
        self.state.turn_stream.lock().await.reset();
        self.state.usage_tracker.lock().await.begin_turn();
        Ok(turn_gen)
    }

    #[cfg(test)]
    pub(super) fn state(&self) -> &Arc<CodexState> {
        &self.state
    }

    #[cfg(test)]
    pub(super) async fn begin_turn_for_test(&self, turn_id: &str) {
        if let Ok(turn_gen) = self.begin_turn_state(false).await
            && let Some(live) = self.state.conn.get().await
        {
            let _ = self
                .state
                .conn
                .bind_turn(&live, &self.state.flags, turn_gen)
                .await;
        }
        *self.state.active_turn_id.lock().await = Some(turn_id.to_owned());
    }
}

#[async_trait]
impl DriverSession for CodexSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        let turn_gen = self.begin_turn_state(false).await?;
        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            if let Err(err) = start_turn(&state, turn_gen, &input).await {
                let cancelled = state.flags.is_cancelled();
                let error = (!cancelled).then(|| {
                    redacted_error(ErrorCode::TurnFailed, &err.to_string(), &state.mcp_servers)
                });
                state.finish_turn(turn_gen, false, cancelled, error).await;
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
        // 仅对等待回执叠加 5s 超时，绝不腰斩写帧；同时区分「超时/断链」与「服务端明确拒绝」。
        let waiter = live.rpc.start_call("turn/steer", params).await?;
        let result = match tokio::time::timeout(Duration::from_secs(5), waiter.wait()).await {
            Err(_) => {
                return Err(ProviderError::Process(
                    "turn/steer 等待回执超时，未自动重发".into(),
                ));
            }
            // 连接仍存活时的 RPC 错误回执即服务端明确拒绝（轮次已结束或不匹配）；连接已断开则保留原错误。
            Ok(Err(crate::stdio::jsonrpc::RpcFailure::Remote(detail))) if !live.rpc.is_closed() => {
                return Err(ProviderError::Unsupported(format!(
                    "Codex 拒绝插话: {detail}"
                )));
            }
            Ok(other) => other?,
        };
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
            .reply_ok(pending.rpc_id, reply_for_decision(&pending.kind, decision))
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
        let (turn_gen, turn_id, compacting, pending) = {
            let _gate = self.state.start_gate.lock().await;
            let Some(turn_gen) = self.state.flags.mark_cancelled() else {
                return Ok(());
            };
            (
                turn_gen,
                self.state.active_turn_id.lock().await.clone(),
                self.state.compacting.load(Ordering::SeqCst),
                self.state.take_pending(None).await,
            )
        };
        CodexState::reply_cancelled(pending).await;
        if let (Some(turn_id), Some(live)) = (
            turn_id,
            self.state
                .conn
                .get_alive_for_turn(&self.state.flags, turn_gen)
                .await,
        ) {
            interrupt_live_turn(&self.state, &live, turn_gen, &turn_id).await;
        } else if compacting {
            self.state.finish_turn(turn_gen, false, true, None).await;
        }
        Ok(())
    }

    async fn set_model(
        &self,
        model: &str,
        effort: Option<&str>,
        fast: bool,
        _thinking: bool,
        _context_tier: Option<&str>,
    ) -> Result<(), ProviderError> {
        *self.state.model.lock().await = model.to_string();
        *self.state.effort.lock().await = effort.map(str::to_string);
        let prev_fast = {
            let mut guard = self.state.fast.lock().await;
            let prev = *guard;
            *guard = fast;
            prev
        };
        if prev_fast != fast {
            // 串行发送设置更新并回读最新 `fast`，防止并发快切 `true -> false` 乱序覆盖服务端档位。
            let _settings = self.state.settings_gate.lock().await;
            if let Some(live) = self.state.conn.get_alive().await {
                let latest_fast = *self.state.fast.lock().await;
                let service_tier = if latest_fast { "fast" } else { "default" };
                if let Err(err) = live
                    .rpc
                    .call(
                        "thread/settings/update",
                        json!({ "threadId": live.thread_id, "serviceTier": service_tier }),
                        Some(Duration::from_secs(3)),
                    )
                    .await
                {
                    tracing::warn!(
                        "Codex thread/settings/update(serviceTier={service_tier}) 失败，将在下轮 turn/start 显式兜底: {}",
                        redact_mcp_secrets(&err.to_string(), &self.state.mcp_servers)
                    );
                }
            }
        }
        Ok(())
    }

    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError> {
        *self.state.permission.lock().await = permission;
        Ok(())
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        let turn_gen = self.begin_turn_state(true).await?;
        tokio::spawn(run_compact(Arc::clone(&self.state), turn_gen));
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
        let _ = tokio::time::timeout(STOP_DRAIN_TIMEOUT, async {
            CodexState::reply_cancelled(self.state.take_pending(None).await).await;
        })
        .await;
        self.state.conn.shutdown().await;
        Ok(())
    }
}

async fn run_compact(state: Arc<CodexState>, turn_gen: u64) {
    if !state.flags.running(turn_gen) {
        finish_cancelled_compact(&state, turn_gen).await;
        return;
    }
    let live = match state.ensure_ready().await {
        Ok(live) => live,
        Err(err) => {
            finish_compact_error(&state, turn_gen, ErrorCode::ProviderUnavailable, err).await;
            return;
        }
    };
    run_compact_with_live(&state, turn_gen, live).await;
}

async fn run_compact_with_live(state: &Arc<CodexState>, turn_gen: u64, live: Arc<LiveCodex>) {
    // 握手期间压缩可能已被打断，或连接在绑定前已断流，必须原子绑定并兜底收尾防悬空。
    if !state.flags.running(turn_gen) {
        finish_cancelled_compact(state, turn_gen).await;
        return;
    }
    if state
        .conn
        .bind_turn(&live, &state.flags, turn_gen)
        .await
        .is_none()
    {
        finish_compact_error(
            state,
            turn_gen,
            ErrorCode::AgentExited,
            ProviderError::Process("Codex 连接在发送前已断开".into()),
        )
        .await;
        return;
    }
    match live
        .rpc
        .call_detailed(
            "thread/compact/start",
            json!({ "threadId": live.thread_id }),
            Some(TURN_START_TIMEOUT),
        )
        .await
    {
        Ok(_) => {
            // 回包到达时压缩轮次已取消或被新轮替代，关停连接防止孤儿压缩任务污染后续回合。
            if !state.flags.running(turn_gen) {
                live.rpc.shutdown().await;
                finish_cancelled_compact(state, turn_gen).await;
            }
        }
        Err(err) => {
            // 本地超时或断链不确定服务端是否已启动压缩，必须关停连接；远端明确拒绝保留连接存活。
            if matches!(err, crate::stdio::jsonrpc::RpcFailure::Local(_)) {
                live.rpc.shutdown().await;
            }
            finish_compact_error(state, turn_gen, ErrorCode::TurnFailed, err.into()).await;
        }
    }
}

async fn finish_cancelled_compact(state: &CodexState, turn_gen: u64) {
    if state.flags.current() == Some(turn_gen) && state.flags.is_cancelled() {
        state.finish_turn(turn_gen, false, true, None).await;
    }
}

async fn finish_compact_error(
    state: &CodexState,
    turn_gen: u64,
    code: ErrorCode,
    err: ProviderError,
) {
    if state.flags.running(turn_gen) {
        let error = redacted_error(code, &err.to_string(), &state.mcp_servers);
        state.finish_turn(turn_gen, false, false, Some(error)).await;
    } else {
        finish_cancelled_compact(state, turn_gen).await;
    }
}

async fn start_turn(
    state: &Arc<CodexState>,
    turn_gen: u64,
    input: &TurnInput,
) -> Result<(), ProviderError> {
    let live = state.ensure_ready().await?;
    if !state.flags.running(turn_gen) {
        return Err(ProviderError::Process("已打断".into()));
    }
    if state
        .conn
        .bind_turn(&live, &state.flags, turn_gen)
        .await
        .is_none()
    {
        return Err(ProviderError::Process(if state.flags.running(turn_gen) {
            "Codex 连接在发送前已断开".into()
        } else {
            "已打断".into()
        }));
    }
    live.rpc.begin_turn().await;
    if !state.flags.running(turn_gen) {
        return Err(ProviderError::Process("已打断".into()));
    }
    let model = state.model.lock().await.clone();
    let effort = state.effort.lock().await.clone();
    let fast = *state.fast.lock().await;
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
    params["serviceTier"] = Value::String(if fast { "fast" } else { "default" }.to_string());
    // 允许入站泵在等待回执期间继续消费，避免通知填满有界通道后堵住回执。
    {
        let mut gate = state.start_gate.lock().await;
        if !state.flags.running(turn_gen) {
            return Err(ProviderError::Process("已打断".into()));
        }
        *gate = Some(Default::default());
    }
    let res = match live
        .rpc
        .call_detailed("turn/start", params, Some(TURN_START_TIMEOUT))
        .await
    {
        Ok(res) => res,
        Err(err) => {
            // 超时或本地未知结果时服务端可能已接收 turn/start，关停连接杜绝孤儿原生回合冲突。
            if matches!(err, crate::stdio::jsonrpc::RpcFailure::Local(_)) {
                live.rpc.shutdown().await;
            }
            return Err(err.into());
        }
    };
    let tid = res
        .pointer("/turn/id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ProviderError::Process("Codex turn/start 未返回 turn.id".into()))?;
    let cancelled = {
        let _gate = state.start_gate.lock().await;
        if state.flags.current() != Some(turn_gen) {
            return Ok(());
        }
        *state.active_turn_id.lock().await = Some(tid.to_string());
        state.flags.is_cancelled()
    };
    super::routing::replay(state, &live.rpc, turn_gen).await;
    if cancelled && state.flags.current() == Some(turn_gen) {
        interrupt_live_turn(state, &live, turn_gen, tid).await;
    }
    Ok(())
}

/// 统一发送原生 `turn/interrupt`：失败或通道已关闭时兜底收尾防卡死，并回收本轮子进程树。
async fn interrupt_live_turn(state: &CodexState, live: &LiveCodex, turn_gen: u64, turn_id: &str) {
    let children = live.rpc.turn_children().await;
    let ok = if state.flags.current() == Some(turn_gen) {
        !live.rpc.is_closed()
            && live
                .rpc
                .call(
                    "turn/interrupt",
                    json!({ "threadId": live.thread_id, "turnId": turn_id }),
                    Some(Duration::from_secs(5)),
                )
                .await
                .is_ok()
    } else {
        true
    };
    // 本轮 ReapScope::Turn 快照仅含本轮已验证 Identity，快返 cancelled 时也必须无条件回收。
    if let Some(children) = children {
        children.reap().await;
    }
    if !ok && state.flags.current() == Some(turn_gen) {
        state.finish_turn(turn_gen, false, true, None).await;
    }
}

#[cfg(test)]
impl CodexSession {
    pub(super) async fn setup_duplex_for_test(
        thread_id: &str,
    ) -> (
        Self,
        mpsc::UnboundedReceiver<DriverEvent>,
        crate::test_support::TestPeer,
    ) {
        let (state, events) = CodexState::for_test();
        Self::attach_duplex_for_test(state, events, thread_id).await
    }

    pub(super) async fn attach_duplex_for_test(
        state: CodexState,
        events: mpsc::UnboundedReceiver<DriverEvent>,
        thread_id: &str,
    ) -> (
        Self,
        mpsc::UnboundedReceiver<DriverEvent>,
        crate::test_support::TestPeer,
    ) {
        let (rpc, inbound, peer) = crate::test_support::duplex_rpc(8192);
        let state = Arc::new(state);
        tokio::spawn(crate::codex::conn::pump_inbound(
            Arc::clone(&state),
            Arc::clone(&rpc),
            inbound,
        ));
        state
            .conn
            .set(Arc::new(LiveCodex {
                rpc,
                thread_id: thread_id.into(),
            }))
            .await;
        (Self { state }, events, peer)
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
