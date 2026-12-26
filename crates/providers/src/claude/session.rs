//! Claude Code `DriverSession` 实现：发送轮次、审批与提问回包、热切模型/权限与原生打断。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ErrorCode, PermissionMode};
use serde_json::json;
use tokio::sync::{Mutex, Notify, mpsc, watch};
use uuid::Uuid;

use crate::auto_compact::{ClaudeAutoCompact, parse_claude_launch_auto_compact};
use crate::claude::conn::{AppliedEffort, ClaudeModelState, ClaudeState, ReconcileOutcome};
use crate::claude::control::{
    build_control_request, build_permission_response, build_question_response, build_user_frame,
};
use crate::claude::map::ClaudeTurnParser;
use crate::claude::probe::ClaudeInitCache;
use crate::claude::quota::ClaudeQuotaCache;
use crate::redact::redact_mcp_secrets;
use crate::session_kit::{
    ConnSlot, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags, append_stderr_detail,
    classify_driver_error, redacted_error, spawn_cancel_grace, trim_non_empty,
};
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{
    DriverEvent, DriverProcessStatus, DriverSession, ProviderError, SessionLaunchSpec, TurnInput,
};

const INTERRUPT_SEND_TIMEOUT: Duration = Duration::from_millis(1500);
const DEFAULT_CANCEL_GRACE_MS: u64 = 5_000;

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
            }
            Some(ClaudeAutoCompact::Tokens(tokens)) => auto_compact_tokens = Some(tokens),
            None => {}
        }
        let parser_ext_id = external_id.clone();
        let (stopped_tx, _) = watch::channel(false);
        let state = Arc::new(ClaudeState {
            bin,
            cwd: spec.cwd,
            env,
            mcp_servers: spec.mcp_servers,
            auto_compact_tokens,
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
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            questions: PendingMap::default(),
            control_waiters: std::sync::Mutex::new(HashMap::new()),
            parser: Mutex::new(ClaudeTurnParser::new(parser_ext_id)),
            quota_cache,
            init_cache,
            flags: TurnFlags::default(),
            sent_turn: Mutex::new(0),
            sent_turn_notify: Notify::new(),
            stopped_tx,
            cancel_grace_ms: AtomicU64::new(DEFAULT_CANCEL_GRACE_MS),
        });
        // 与 ACP / Codex 对齐：后台静默预热常驻进程，降低首条消息等待耗时；仅持 Weak 避免阻断会话提前丢弃。
        let warm = Arc::downgrade(&state);
        tokio::spawn(async move {
            let Some(warm) = warm.upgrade() else {
                return;
            };
            if warm.flags.is_stopped() {
                return;
            }
            if let Err(err) = warm.ensure_channel().await {
                tracing::debug!(
                    "Claude 后台预热未就绪，将在首轮发送时重试: {}",
                    redact_mcp_secrets(&err.to_string(), &warm.mcp_servers)
                );
            }
        });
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
            let state = Arc::clone(&self.state);
            handle.spawn(async move {
                state.shutdown_for_drop().await;
            });
        }
    }
}

#[async_trait]
impl DriverSession for ClaudeSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        let turn_gen = {
            let _gate = self.state.sent_turn.lock().await;
            let turn_gen = self.state.flags.try_begin_turn()?;
            self.state.parser.lock().await.reset_turn();
            turn_gen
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
            let bound_conn = {
                let mut sent = state.sent_turn.lock().await;
                if state.flags.running(turn_gen) {
                    if let Some(conn_gen) = state
                        .channel
                        .bind_turn(&channel, &state.flags, turn_gen)
                        .await
                    {
                        *sent = turn_gen;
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
            let result = channel.send(&build_user_frame(&input)).await;
            if result.is_err() {
                let mut sent = state.sent_turn.lock().await;
                if *sent == turn_gen {
                    *sent = 0;
                }
            }
            if let Err(err) = result {
                let cancelled = state.flags.was_cancelled(turn_gen);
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
        let reply = build_permission_response(&pending.request_id, decision, &pending.input, false);
        pending.channel.send(&reply).await
    }

    async fn respond_question(&self, question_id: &str, answer: &str) -> Result<(), ProviderError> {
        let pending = self
            .state
            .questions
            .take(question_id, "未找到待回答的提问")
            .await?;
        let reply = build_question_response(
            &pending.request_id,
            &pending.input,
            &pending.question_keys,
            answer,
        );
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
        let next_effort = trim_non_empty(effort);
        let next_tier = trim_non_empty(context_tier);
        let (my_rev, prev_target) = {
            let mut m = self.state.model_state.lock().await;
            let prev = (
                m.model.clone(),
                m.context_tier.clone(),
                m.effort.clone(),
                m.fast,
                m.thinking,
            );
            let rev = m.set_target(model.to_string(), next_tier, next_effort, fast, thinking);
            (rev, prev)
        };
        if self.state.flags.is_active() {
            return Ok(());
        }
        let _ready = self.state.ready_gate.lock().await;
        if self.state.flags.is_active() {
            return Ok(());
        }
        let target = {
            let m = self.state.model_state.lock().await;
            if m.revision != my_rev {
                return Ok(());
            }
            let wire_model = self.state.wire_model(&m.model, m.context_tier.as_deref());
            (wire_model, m.effort.clone(), m.fast, m.thinking)
        };
        if let Some(ch) = self.state.channel.get_alive().await {
            let outcome = self
                .state
                .reconcile_live_selection(&ch, &target.0, target.1.as_deref(), target.2, target.3)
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
                        m.model = prev_target.0;
                        m.context_tier = prev_target.1;
                        m.effort = prev_target.2;
                        m.fast = prev_target.3;
                        m.thinking = prev_target.4;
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

    async fn process_status(&self) -> DriverProcessStatus {
        self.state.channel.process_status().await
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
        json!({ "subtype": "interrupt" }),
    );
    let children = ch.turn_children().await;
    let sent_ok = if state.flags.current() == Some(turn_gen) {
        !ch.is_closed()
            && matches!(
                tokio::time::timeout(INTERRUPT_SEND_TIMEOUT, ch.send(&frame)).await,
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
mod drop_tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use mesh_protocol::ExternalMcpServer;

    #[tokio::test]
    async fn dropping_claude_session_terminates_child_releases_state_and_removes_mcp_temp_file() {
        let dir = std::env::temp_dir().join(format!("mesh-claude-drop-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create dir");
        let bin = dir.join("fake-claude");
        let args_log = dir.join("args.log");
        let script = format!(
            r#"#!/bin/sh
if [ "$1" = "--warmup" ]; then exit 0; fi
printf '%s\n' "$@" > "{}"
IFS= read -r line
id=${{line#*\"request_id\":\"}}
id=${{id%%\"*}}
printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s"}}}}\n' "$id"
while IFS= read -r _; do :; done
"#,
            args_log.display()
        );
        std::fs::write(&bin, script).expect("write script");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert!(
            std::process::Command::new(&bin)
                .arg("--warmup")
                .status()
                .expect("warmup")
                .success()
        );

        let spec = SessionLaunchSpec {
            cwd: dir.clone(),
            model: "sonnet".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            permission: PermissionMode::Auto,
            external_id: None,
            mcp_servers: vec![ExternalMcpServer {
                name: "secret_srv".into(),
                command: "/bin/true".into(),
                args: vec![],
                env: vec![("API_TOKEN".into(), "super-secret-value".into())],
            }],
            auto_compact: None,
            system_prompt: None,
        };
        let (session, mut rx) = ClaudeSession::open(
            bin,
            spec,
            Arc::new(ClaudeQuotaCache::default()),
            Arc::new(ClaudeInitCache::default()),
        )
        .expect("open session");
        session.warm_up().await.expect("warm up");

        let pid = session.process_status().await.pid.expect("child pid");
        let mcp_path = std::fs::read_to_string(&args_log)
            .expect("read args")
            .lines()
            .find_map(|line| line.strip_prefix("--mcp-config="))
            .map(PathBuf::from)
            .expect("应传递 --mcp-config= 路径");
        assert!(mcp_path.is_file(), "运行期 MCP 临时密钥文件应存在");

        let weak_state = Arc::downgrade(&session.state);
        // 直接 drop 会话（不调用 stop()），验证零进程、State 与密钥文件泄漏。
        drop(session);

        // 等待事件通道彻底关闭（仅当全部 Arc<ClaudeState> 与 pump_claude 释放后发生）。
        tokio::time::timeout(Duration::from_secs(3), async {
            while rx.recv().await.is_some() {}
        })
        .await
        .expect("drop 后 ClaudeState 与后台泵必须在有界时间内彻底退出");

        assert!(
            weak_state.upgrade().is_none(),
            "ClaudeState 不得残留强引用环"
        );
        assert!(
            !mcp_path.exists(),
            "含 MCP 密钥的 PrivateTempFile 必须已删除"
        );
        let alive = std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        assert!(!alive, "drop 后常驻子进程 PID {pid} 必须已终止");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
