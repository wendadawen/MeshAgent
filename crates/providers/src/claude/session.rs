//! Claude Code `DriverSession` 实现：发送轮次、审批与提问回包、热切模型/权限与原生打断。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ClaudeCacheTtlConfig, ErrorCode, PermissionMode};
use serde_json::json;
use tokio::sync::{Mutex, Notify, mpsc, watch};
use uuid::Uuid;

use crate::auto_compact::{
    ClaudeAutoCompact, MAX_AUTO_COMPACT_TOKENS, parse_claude_launch_auto_compact,
};
use crate::claude::conn::{AppliedEffort, ClaudeModelState, ClaudeState, ReconcileOutcome};
use crate::claude::control::{
    build_control_request, build_permission_response, build_question_response, build_user_frame,
};
use crate::claude::map::ClaudeTurnParser;
use crate::claude::probe::ClaudeInitCache;
use crate::claude::quota::ClaudeQuotaCache;
use crate::session_kit::{
    ConnSlot, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags, append_stderr_detail,
    classify_driver_error, redacted_error, spawn_cancel_grace, spawn_warm_up, trim_non_empty,
};
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{
    DriverEvent, DriverProcessStatus, DriverSession, ProviderError, SessionLaunchSpec, TurnInput,
};

fn append_cache_env(env: &mut Vec<(String, String)>, cfg: ClaudeCacheTtlConfig) {
    for (key, ttl) in [
        ("CLAUDE_CODE_PROMPT_CACHE_TTL", cfg.main),
        ("CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL", cfg.subagent),
    ] {
        if let Some(value) = ttl.as_cli_str() {
            env.push((key.into(), value.into()));
        }
    }
}

const INTERRUPT_SEND_TIMEOUT: Duration = Duration::from_millis(1500);
const DEFAULT_CANCEL_GRACE_MS: u64 = 5_000;
/// 写 `user` 帧遇 `BrokenPipe` 时等待 `pump_claude` 排空 stdout 尾帧（如结构化 429 错误）的有界上限（略大于 500ms 看门狗）。
const BROKEN_PIPE_WAIT_LIMIT: Duration = Duration::from_millis(650);

pub(crate) struct ClaudeSession {
    state: Arc<ClaudeState>,
}

impl ClaudeSession {
    pub(crate) fn open(
        bin: PathBuf,
        spec: SessionLaunchSpec,
        quota_cache: Arc<ClaudeQuotaCache>,
        init_cache: Arc<ClaudeInitCache>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        super::validate_claude_tier_and_effort(
            spec.context_tier.as_deref(),
            spec.effort.as_deref(),
        )?;
        super::validate_claude_auto_compact(spec.auto_compact.as_deref())?;
        let external_id = trim_non_empty(spec.external_id.as_deref());
        let (events, rx) = mpsc::unbounded_channel();
        let mut env = Vec::new();
        let mut auto_compact_tokens = None;
        match parse_claude_launch_auto_compact(spec.auto_compact.as_deref()) {
            Some(ClaudeAutoCompact::Disable) => {
                env.push(("DISABLE_AUTO_COMPACT".into(), "1".into()))
            }
            Some(ClaudeAutoCompact::Percent(pct)) => {
                env.push(("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE".into(), pct));
                // 1M 窗口下只给百分比会被 CLI 忽略，必须同时显式给出窗口；超大值由 CLI 收到模型真实窗口，换模型也不用重算。
                auto_compact_tokens = Some(MAX_AUTO_COMPACT_TOKENS.to_string());
            }
            Some(ClaudeAutoCompact::Tokens(tokens)) => auto_compact_tokens = Some(tokens),
            None => {}
        }
        if let Some(cfg) = spec.claude_cache_ttl {
            append_cache_env(&mut env, cfg);
        }
        let parser_ext_id = external_id.clone();
        let (stopped_tx, _) = watch::channel(false);
        let state = Arc::new(ClaudeState {
            bin,
            cwd: spec.cwd,
            env,
            mcp_servers: spec.mcp_servers,
            auto_compact_tokens,
            cache_ttl: spec.claude_cache_ttl,
            system_prompt: trim_non_empty(spec.system_prompt.as_deref()),
            events,
            external_id: Mutex::new(external_id),
            model_state: Mutex::new(ClaudeModelState {
                revision: 0,
                model: spec.model,
                context_tier: trim_non_empty(spec.context_tier.as_deref()),
                effort: trim_non_empty(spec.effort.as_deref()),
                fast: spec.fast,
                thinking: spec.thinking,
                applied_effort: AppliedEffort::Unset,
                applied_fast: None,
                applied_thinking: None,
                applied_model: None,
            }),
            permission: Mutex::new(spec.permission),
            channel: ConnSlot::default(),
            active_channel: std::sync::Mutex::new(None),
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            questions: PendingMap::default(),
            in_flight_control_ids: std::sync::Mutex::new(HashSet::new()),
            control_waiters: std::sync::Mutex::new(HashMap::new()),
            parser: Mutex::new(ClaudeTurnParser::new(parser_ext_id)),
            quota_cache,
            init_cache,
            flags: TurnFlags::default(),
            steers: Default::default(),
            steer_gate: Mutex::new(()),
            sent_turn: Mutex::new(0),
            sent_turn_notify: Notify::new(),
            background_tasks: AtomicBool::new(false),
            stopped_tx,
            cancel_grace_ms: AtomicU64::new(DEFAULT_CANCEL_GRACE_MS),
        });
        // 与 ACP / Codex 对齐：后台静默预热常驻进程，降低首条消息等待耗时；仅持 Weak 避免阻断会话提前丢弃。
        let _ = spawn_warm_up(
            &state,
            "Claude",
            |s| s.flags.is_stopped(),
            |s| &s.mcp_servers,
            |warm| async move { warm.ensure_channel().await.map(|_| ()) },
        );
        Ok((Self { state }, rx))
    }

    #[cfg(test)]
    pub(super) fn from_state(state: Arc<ClaudeState>) -> Self {
        Self { state }
    }

    #[cfg(test)]
    pub(super) fn set_cancel_grace_for_test(&self, grace: Duration) {
        let ms = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX);
        self.state.cancel_grace_ms.store(ms, Ordering::SeqCst);
    }
}

impl Drop for ClaudeSession {
    fn drop(&mut self) {
        self.state.flags.mark_stopped();
        let _ = self.state.stopped_tx.send(true);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            // 有 Tokio runtime 时保留槽位中的通道交给异步任务执行 `shutdown()` -> `terminate_with_turn`，
            // 避免提前摘空导致脱离进程组的 `setsid` 孙进程漏收；仅单独收尾尚未入槽的握手期通道。
            let handshake_ch = self.state.abort_channel_sync();
            let state = Arc::clone(&self.state);
            handle.spawn(async move {
                state.shutdown_for_drop().await;
                if let Some(ch) = handshake_ch {
                    ch.shutdown().await;
                }
            });
        } else {
            // 无 Tokio runtime 时同步摘槽并仅对仍未 `wait()` 回收的进程组发强杀。
            let _ = self.state.channel.abort_and_kill_sync(true);
            if let Some(ch) = self.state.abort_channel_sync() {
                ch.abort_and_kill_sync();
            }
        }
    }
}

#[async_trait]
impl DriverSession for ClaudeSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        let turn_gen = loop {
            let active = {
                let _gate = self.state.sent_turn.lock().await;
                match self.state.flags.try_begin_turn() {
                    Ok(turn_gen) => {
                        self.state.parser.lock().await.reset_turn();
                        break turn_gen;
                    }
                    Err(err) => self.state.flags.current().ok_or(err)?,
                }
            };
            if self.state.join_self_turn(active, &input).await {
                return Ok(());
            }
            // 那一段正在收尾，等它结束再开新轮。
            tokio::time::timeout(STOP_DRAIN_TIMEOUT, self.state.flags.wait_finished(active))
                .await
                .map_err(|_| ProviderError::Process("当前已有轮次在执行".into()))?;
        };

        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            let channel = tokio::select! {
                biased;
                _ = state.flags.wait_cancelled(turn_gen) => {
                    state.finish_turn(turn_gen, false, true, None, None).await;
                    return;
                }
                res = state.ensure_channel() => match res {
                    Ok(ch) => ch,
                    Err(err) => {
                        if state.flags.was_cancelled(turn_gen) {
                            state.finish_turn(turn_gen, false, true, None, None).await;
                        } else {
                            let error = classify_driver_error(
                                &err,
                                false,
                                "",
                                ErrorCode::ProviderUnavailable,
                                &state.mcp_servers,
                            );
                            state
                                .finish_turn(turn_gen, false, false, Some(error), None)
                                .await;
                        }
                        return;
                    }
                }
            };
            if !state.flags.running(turn_gen) {
                if state.flags.current() == Some(turn_gen) {
                    state.finish_turn(turn_gen, false, true, None, None).await;
                }
                return;
            }
            tokio::select! {
                biased;
                _ = state.flags.wait_cancelled(turn_gen) => {
                    state.finish_turn(turn_gen, false, true, None, None).await;
                    return;
                }
                () = channel.begin_turn() => {}
            }
            let opening = Uuid::new_v4().to_string();
            let bound_conn = {
                let mut sent = state.sent_turn.lock().await;
                if state.flags.running(turn_gen) {
                    if let Some(conn_gen) = state
                        .channel
                        .bind_turn(&channel, &state.flags, turn_gen)
                        .await
                    {
                        let applied = state.model_state.lock().await.applied_model.clone();
                        state.parser.lock().await.applied_model = applied;
                        *sent = turn_gen;
                        state.steer_ledger().begin(turn_gen, opening.clone());
                        state.sent_turn_notify.notify_waiters();
                        Some(conn_gen)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            let Some(conn_gen) = bound_conn else {
                let cancelled = state.flags.was_cancelled(turn_gen);
                let error = if cancelled {
                    None
                } else {
                    let stderr = channel.stderr_snapshot().await;
                    let detail = append_stderr_detail("Claude 连接在发送前已断开", &stderr);
                    Some(redacted_error(
                        ErrorCode::AgentExited,
                        &detail,
                        &state.mcp_servers,
                    ))
                };
                state
                    .finish_turn(turn_gen, false, cancelled, error, None)
                    .await;
                return;
            };
            // 不持 `sent_turn` 跨越 stdin 写入，避免子进程 stdout 背压与入站泵/interrupt 互锁。
            let mut frame = build_user_frame(&input);
            frame["uuid"] = opening.into();
            let result = channel.send(&frame).await;
            if result.is_ok() {
                input.accepted(&state.events);
            }
            if let Err(err) = result {
                let cancelled = state.flags.was_cancelled(turn_gen);
                // BrokenPipe 后 stdout 仍保持排空：暂不清 sent_turn，有界等待尾帧（如结构化 429）被入站泵收尾（V50-986）。
                if !cancelled && !channel.is_closed() && !channel.is_writable() {
                    let _ = tokio::time::timeout(BROKEN_PIPE_WAIT_LIMIT, async {
                        loop {
                            let notified = state.sent_turn_notify.notified();
                            tokio::pin!(notified);
                            notified.as_mut().enable();
                            if state.flags.current() != Some(turn_gen) || channel.is_closed() {
                                break;
                            }
                            notified.await;
                        }
                    })
                    .await;
                    if state.flags.current() != Some(turn_gen) {
                        return;
                    }
                }
                {
                    let mut sent = state.sent_turn.lock().await;
                    if *sent == turn_gen {
                        *sent = 0;
                    }
                }
                let error = if cancelled {
                    None
                } else {
                    let closed = channel.is_closed();
                    let stderr = if closed {
                        channel.stderr_snapshot().await
                    } else {
                        String::new()
                    };
                    Some(classify_driver_error(
                        &err,
                        closed,
                        &stderr,
                        ErrorCode::TurnFailed,
                        &state.mcp_servers,
                    ))
                };
                state
                    .finish_turn(turn_gen, false, cancelled, error, None)
                    .await;
            } else if !state.flags.running(turn_gen)
                && !state.flags.is_stopped()
                && state.flags.current_for_conn(conn_gen) == Some(turn_gen)
            {
                // `interrupt()` 可能抢在 `user` 帧写入前触发，写完后补发一次确保 Claude CLI 中止本轮。
                interrupt_bound_channel(&state, &channel, turn_gen).await;
            }
        });
        Ok(())
    }

    async fn steer(&self, input: &TurnInput) -> Result<(), ProviderError> {
        self.state.steer_turn(input).await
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
        self.state
            .release_control_id(&pending.channel, &pending.request_id);
        if !self.state.flags.running(pending.turn_gen) {
            let reply = build_permission_response(
                &pending.request_id,
                ApprovalDecision::Deny,
                &pending.input,
                true,
            );
            let _ = pending.channel.send(&reply).await;
            return Err(ProviderError::Process(
                "当前轮次已打断或结束，已拒绝审批回包".into(),
            ));
        }
        let reply = build_permission_response(&pending.request_id, decision, &pending.input, false);
        pending.channel.send(&reply).await
    }

    async fn respond_question(
        &self,
        question_id: &str,
        answer: &[mesh_protocol::QuestionAnswer],
    ) -> Result<(), ProviderError> {
        let (pending, values) = self
            .state
            .questions
            .take_question(question_id, |p| p.question.answers(answer))
            .await?;
        self.state
            .release_control_id(&pending.channel, &pending.request_id);
        if !self.state.flags.running(pending.turn_gen) {
            let reply = build_permission_response(
                &pending.request_id,
                ApprovalDecision::Deny,
                &pending.input,
                true,
            );
            let _ = pending.channel.send(&reply).await;
            return Err(ProviderError::Process(
                "当前轮次已打断或结束，已取消提问回答".into(),
            ));
        }
        let reply = build_question_response(&pending.request_id, &pending.input, values);
        pending.channel.send(&reply).await
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        let Some(turn_gen) = self.state.flags.mark_cancelled() else {
            return Ok(());
        };
        let sent = *self.state.sent_turn.lock().await;
        if sent != turn_gen || self.state.flags.current() != Some(turn_gen) {
            return Ok(());
        }
        let _ = tokio::time::timeout(
            STOP_DRAIN_TIMEOUT,
            self.state.cancel_pending_requests(None, true),
        )
        .await;
        if let Some(ch) = self
            .state
            .channel
            .get_alive_for_turn(&self.state.flags, turn_gen)
            .await
        {
            interrupt_bound_channel(&self.state, &ch, turn_gen).await;
        } else if self.state.flags.current() == Some(turn_gen) {
            if self
                .state
                .channel
                .detach_for_turn_and_shutdown(&self.state.flags, turn_gen, &self.state.events)
                .await
            {
                self.state.model_state.lock().await.clear_applied();
            }
            self.state
                .finish_turn(turn_gen, false, true, None, None)
                .await;
        }
        Ok(())
    }

    async fn set_model(
        &self,
        model: &str,
        effort: Option<&str>,
        fast: bool,
        thinking: bool,
        context_tier: Option<&str>,
    ) -> Result<(), ProviderError> {
        let trimmed_model = model.trim();
        if !trimmed_model.is_empty() && !trimmed_model.eq_ignore_ascii_case("default") {
            super::control::validate_cli_token("model", trimmed_model)?;
        }
        super::validate_claude_tier_and_effort(context_tier, effort)?;
        let next_effort = trim_non_empty(effort);
        let next_tier = trim_non_empty(context_tier);
        let (my_rev, prev_target) = {
            let mut m = self.state.model_state.lock().await;
            let prev = m.snapshot_target();
            let rev = m.set_target(
                trimmed_model.to_string(),
                next_tier,
                next_effort,
                fast,
                thinking,
            );
            (rev, prev)
        };
        if self.state.flags.is_active() {
            return Ok(());
        }
        let _ready = self.state.ready_gate.lock().await;
        if self.state.flags.is_active() {
            return Ok(());
        }
        let (wire_model, target) = {
            let m = self.state.model_state.lock().await;
            if m.revision != my_rev {
                return Ok(());
            }
            let wire_model = self.state.wire_model(&m.model, m.context_tier.as_deref());
            (wire_model, m.snapshot_target())
        };
        if let Some(ch) = self.state.channel.get_alive().await {
            let outcome = self
                .state
                .reconcile_live_selection(&ch, &wire_model, &target)
                .await;
            match outcome {
                Ok(ReconcileOutcome::NeedsRestart) => {
                    self.state.detach_channel_and_reset_applied(&ch).await;
                }
                Ok(ReconcileOutcome::Applied) => {}
                Err(err) => {
                    // 远端拒绝后回滚目标态，防止后续正常轮次持续套用非法模型反复失败。
                    let mut m = self.state.model_state.lock().await;
                    if m.revision == my_rev {
                        m.restore_target(prev_target);
                    }
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError> {
        // 底层 Claude CLI 始终保持 `default` 回调模式，确保 `AskUserQuestion` 在全自动模式下也能弹出提问卡片，
        // 普通工具审批由 `handle_control_request` 按最新 `state.permission` 即时生效。
        *self.state.permission.lock().await = permission;
        Ok(())
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        self.send_turn(TurnInput::text("/compact")).await
    }

    async fn ready_for_turn(&self) -> bool {
        let model = self.state.model_state.lock().await;
        let wire = self
            .state
            .wire_model(&model.model, model.context_tier.as_deref());
        model.matches_applied(&wire) && self.state.channel.get_alive().await.is_some()
    }
    async fn process_status(&self) -> DriverProcessStatus {
        self.state.channel.process_status().await
    }

    async fn has_background_tasks(&self) -> bool {
        self.state.background_tasks.load(Ordering::SeqCst)
            && self.state.channel.get_alive().await.is_some()
    }

    async fn warm_up(&self) -> Result<(), ProviderError> {
        self.state.ensure_channel().await?;
        Ok(())
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        self.state.flags.mark_stopped();
        let _ = self.state.stopped_tx.send(true);
        let _ = tokio::time::timeout(
            STOP_DRAIN_TIMEOUT,
            self.state.cancel_pending_requests(None, true),
        )
        .await;
        self.state.channel.shutdown().await;
        if let Some(ch) = self.state.abort_channel_sync() {
            ch.shutdown().await;
        }
        // 摘空槽位后立即收尾活跃轮次，避免等待审批/提问期间 stop() 吞掉 TurnFinished。
        if let Some(turn_gen) = self.state.flags.current() {
            self.state
                .finish_turn(turn_gen, false, true, None, None)
                .await;
        }
        Ok(())
    }
}

async fn interrupt_bound_channel(state: &Arc<ClaudeState>, ch: &Arc<NdjsonChannel>, turn_gen: u64) {
    let frame = build_control_request(
        &Uuid::new_v4().to_string(),
        // 不带 `cancel_queued` 时，排着的插话会在打断后自己开跑。
        json!({ "subtype": "interrupt", "cancel_queued": true }),
    );
    let children = ch.turn_children().await;
    let sent_ok = if state.flags.current() == Some(turn_gen) {
        let send = async {
            let _gate = state.steer_gate.lock().await;
            ch.send(&frame).await
        };
        !ch.is_closed()
            && matches!(
                tokio::time::timeout(INTERRUPT_SEND_TIMEOUT, send).await,
                Ok(Ok(()))
            )
    } else {
        true
    };
    if let Some(children) = children {
        children.reap().await;
    }
    if state.flags.current() != Some(turn_gen) {
        return;
    }
    if !sent_ok {
        state.detach_channel_and_reset_applied(ch).await;
        state.finish_turn(turn_gen, false, true, None, None).await;
        return;
    }
    spawn_claude_cancel_grace(Arc::clone(state), turn_gen);
}

fn spawn_claude_cancel_grace(state: Arc<ClaudeState>, turn_gen: u64) {
    let grace = Duration::from_millis(state.cancel_grace_ms.load(Ordering::SeqCst));
    spawn_cancel_grace(
        state,
        |s| &s.flags,
        turn_gen,
        grace,
        |state, turn_gen| async move {
            if state
                .channel
                .detach_for_turn_and_shutdown(&state.flags, turn_gen, &state.events)
                .await
            {
                state.model_state.lock().await.clear_applied();
            }
            state.finish_turn(turn_gen, false, true, None, None).await;
        },
    );
}

#[cfg(all(test, unix))]
#[path = "session_drop_tests.rs"]
mod drop_tests;
