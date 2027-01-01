//! Codex `DriverSession` 实现：后台预热、轮次执行、图片与推理强度透传、提问/审批回包与原生打断。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, watch};

use crate::codex::conn::CodexState;
use crate::codex::elicitation::{reply_for_cancel, reply_for_decision};
use crate::codex::map::build_turn_input;
use crate::codex::quota::CodexQuotaCache;
use crate::codex::stream::CodexTurnStream;
#[cfg(test)]
use crate::codex::turn::run_compact_with_live;
use crate::codex::turn::{interrupt_live_turn, run_compact, run_turn};
use crate::codex::usage::CodexUsageTracker;
use crate::redact::redact_mcp_secrets;
use crate::session_kit::{
    ConnSlot, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags, spawn_warm_up, trim_non_empty,
};
use crate::stdio::jsonrpc::RpcFailure;
use crate::traits::{
    DriverEvent, DriverProcessStatus, DriverSession, ProviderError, SessionLaunchSpec, TurnInput,
};

const DEFAULT_CANCEL_GRACE_MS: u64 = 5_000;

fn validate_codex_options(
    effort: Option<&str>,
    thinking: bool,
    context_tier: Option<&str>,
) -> Result<Option<String>, ProviderError> {
    if thinking {
        return Err(ProviderError::InvalidInput(
            "Codex 不支持显式 thinking 开关".into(),
        ));
    }
    if let Some(tier) = context_tier.map(str::trim).filter(|s| !s.is_empty()) {
        return Err(ProviderError::InvalidInput(format!(
            "Codex 不支持自定义 context_tier 参数值: {tier}"
        )));
    }
    let cleaned_effort = trim_non_empty(effort);
    if let Some(eff) = cleaned_effort.as_deref()
        && !matches!(
            eff.to_ascii_lowercase().as_str(),
            "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
        )
    {
        return Err(ProviderError::InvalidInput(format!(
            "非法的 Codex effort 参数值: {eff}"
        )));
    }
    Ok(cleaned_effort)
}

pub(crate) struct CodexSession {
    pub(super) state: Arc<CodexState>,
}

impl CodexSession {
    pub(crate) fn open(
        bin: PathBuf,
        spec: SessionLaunchSpec,
        quota_cache: Arc<CodexQuotaCache>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let cleaned_effort = validate_codex_options(
            spec.effort.as_deref(),
            spec.thinking,
            spec.context_tier.as_deref(),
        )?;
        let (events, rx) = mpsc::unbounded_channel();
        let auto_compact_tokens =
            crate::auto_compact::parse_codex_launch_auto_compact(spec.auto_compact.as_deref());
        let (stopped_tx, _) = watch::channel(false);
        let state = Arc::new(CodexState {
            bin,
            cwd: spec.cwd,
            mcp_servers: spec.mcp_servers,
            auto_compact_tokens,
            system_prompt: trim_non_empty(spec.system_prompt.as_deref()),
            events,
            external_id: Mutex::new(trim_non_empty(spec.external_id.as_deref())),
            model: Mutex::new(spec.model.trim().to_string()),
            effort: Mutex::new(cleaned_effort),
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
            stopped_tx,
            compacting: AtomicBool::new(false),
            cancel_grace_ms: AtomicU64::new(DEFAULT_CANCEL_GRACE_MS),
        });

        let _ = spawn_warm_up(
            &state,
            "Codex",
            |s| s.flags.is_stopped(),
            |s| &s.mcp_servers,
            |warm| async move { warm.ensure_ready().await.map(|_| ()) },
        );
        Ok((Self { state }, rx))
    }

    pub(super) async fn begin_turn_state(&self) -> Result<u64, ProviderError> {
        let _gate = self.state.start_gate.lock().await;
        let turn_gen = self.state.flags.try_begin_turn()?;
        self.state.compacting.store(false, Ordering::SeqCst);
        self.state.turn_stream.lock().await.reset();
        self.state.usage_tracker.lock().await.begin_turn();
        Ok(turn_gen)
    }

    #[cfg(test)]
    pub(super) fn state(&self) -> &Arc<CodexState> {
        &self.state
    }

    #[cfg(test)]
    pub(super) fn set_cancel_grace_for_test(&self, grace: Duration) {
        let ms = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX);
        self.state.cancel_grace_ms.store(ms, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(super) async fn begin_turn_for_test(&self, turn_id: &str) {
        if let Ok(turn_gen) = self.begin_turn_state().await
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
        let turn_gen = self.begin_turn_state().await?;
        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            run_turn(&state, turn_gen, &input).await;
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
        if !state.approvals.is_empty().await || !state.questions.is_empty().await {
            return Err(ProviderError::Unsupported(
                "当前轮次正在等待审批或提问回答，请排队发送".into(),
            ));
        }
        let params = json!({
            "threadId": live.thread_id,
            "expectedTurnId": turn_id,
            "input": build_turn_input(input),
        });
        let waiter = live.rpc.start_call("turn/steer", params).await?;
        let result = match tokio::time::timeout(Duration::from_secs(5), waiter.wait()).await {
            Err(_) => {
                return Err(ProviderError::Process(
                    "turn/steer 等待回执超时，未自动重发".into(),
                ));
            }
            Ok(Err(RpcFailure::Remote(detail))) if !live.rpc.is_closed() => {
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
        if !self.state.flags.running(pending.turn_gen) {
            let _ = pending
                .rpc
                .reply_ok(pending.rpc_id, reply_for_cancel(&pending.kind))
                .await;
            return Err(ProviderError::Process(
                "当前轮次已打断或结束，已拒绝审批回包".into(),
            ));
        }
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
        if !self.state.flags.running(pending.turn_gen) {
            let _ = pending
                .rpc
                .reply_ok(pending.rpc_id, json!({ "answers": {} }))
                .await;
            return Err(ProviderError::Process(
                "当前轮次已打断或结束，已取消提问回答".into(),
            ));
        }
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
        let _ =
            tokio::time::timeout(STOP_DRAIN_TIMEOUT, CodexState::reply_cancelled(pending)).await;
        if let Some(turn_id) = turn_id {
            if let Some(live) = self
                .state
                .conn
                .get_alive_for_turn(&self.state.flags, turn_gen)
                .await
            {
                interrupt_live_turn(&self.state, &live, turn_gen, &turn_id).await;
            } else {
                let _ = self
                    .state
                    .conn
                    .detach_for_turn_and_shutdown(&self.state.flags, turn_gen, &self.state.events)
                    .await;
                self.state.finish_turn(turn_gen, false, true, None).await;
            }
        } else if compacting {
            // 压缩尚未拿到 turnId 时无法发送 turn/interrupt，必须先摘槽并关停已绑定连接再收尾，杜绝孤儿压缩占位。
            let _ = self
                .state
                .conn
                .detach_for_turn_and_shutdown(&self.state.flags, turn_gen, &self.state.events)
                .await;
            self.state.finish_turn(turn_gen, false, true, None).await;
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
        let cleaned_effort = validate_codex_options(effort, thinking, context_tier)?;
        let trimmed_model = model.trim().to_string();
        {
            let _settings = self.state.settings_gate.lock().await;
            self.state.flags.ensure_running()?;
            *self.state.model.lock().await = trimmed_model.clone();
            *self.state.effort.lock().await = cleaned_effort.clone();
            let prev_fast = {
                let mut guard = self.state.fast.lock().await;
                let prev = *guard;
                *guard = fast;
                prev
            };
            if prev_fast != fast
                && let Some(live) = self.state.conn.get_alive().await
            {
                let service_tier = if fast { "fast" } else { "default" };
                if let Err(err) = live
                    .rpc
                    .call(
                        "thread/settings/update",
                        json!({ "threadId": live.thread_id, "serviceTier": service_tier }),
                        Some(Duration::from_secs(3)),
                    )
                    .await
                {
                    *self.state.fast.lock().await = prev_fast;
                    return Err(ProviderError::Process(redact_mcp_secrets(
                        &format!("Codex 更新 serviceTier={service_tier} 失败: {err}"),
                        &self.state.mcp_servers,
                    )));
                }
            }
        }
        // 持久线程曾下发显式 model/effort 后切回 default/None 时，空闲即拆链防下轮沿用旧覆盖。
        if !self.state.flags.is_active()
            && let Some(live) = self.state.conn.get().await
            && live
                .needs_reset_for(&trimmed_model, cleaned_effort.as_deref())
                .await
        {
            self.state
                .conn
                .detach_if_and_shutdown(
                    |cur| Arc::ptr_eq(cur, &live),
                    &self.state.events,
                    &self.state.flags,
                )
                .await;
        }
        Ok(())
    }

    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError> {
        *self.state.permission.lock().await = permission;
        Ok(())
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        let turn_gen = self.begin_turn_state().await?;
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
        let _ = self.state.stopped_tx.send(true);
        let _ = tokio::time::timeout(STOP_DRAIN_TIMEOUT, async {
            CodexState::reply_cancelled(self.state.take_pending(None).await).await;
        })
        .await;
        self.state.conn.shutdown().await;
        // 摘空槽位后收尾活跃轮次，避免等待审批/提问期间 stop() 永久吞掉 TurnFinished。
        if let Some(turn_gen) = self.state.flags.current() {
            self.state.finish_turn(turn_gen, false, true, None).await;
        }
        Ok(())
    }
}

impl Drop for CodexSession {
    fn drop(&mut self) {
        self.state.flags.mark_stopped();
        let _ = self.state.stopped_tx.send(true);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let state = Arc::clone(&self.state);
            handle.spawn(async move {
                state.shutdown_for_drop().await;
            });
        } else {
            // 仅对仍驻留在 ConnSlot 中且尚未回收的进程组强杀；stop()/detach_* 摘槽后绝不触碰旧 PID。
            let _ = self.state.conn.abort_and_kill_sync(true);
        }
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
mod drop_tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[tokio::test]
    async fn dropping_codex_session_terminates_child_and_breaks_state_cycle() {
        let dir = std::env::temp_dir().join(format!("mesh-codex-drop-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create dir");
        let bin = dir.join("fake-codex");
        let script = r#"#!/bin/sh
if [ "$1" = "--warmup" ]; then exit 0; fi
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=${line#*\"id\":}
      id=${id%%,*}
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"thread/start"'*)
      id=${line#*\"id\":}
      id=${id%%,*}
      printf '{"jsonrpc":"2.0","id":%s,"result":{"thread":{"id":"tid-drop"}}}\n' "$id"
      ;;
  esac
done
"#;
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
            model: "default".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            permission: PermissionMode::Auto,
            external_id: None,
            mcp_servers: Vec::new(),
            auto_compact: None,
            claude_cache_ttl: None,
            system_prompt: None,
        };
        let (session, mut rx) = CodexSession::open(bin, spec, Arc::new(CodexQuotaCache::default()))
            .expect("open codex");
        session.warm_up().await.expect("warm up");
        let pid = session.process_status().await.pid.expect("child pid");
        let weak_state = Arc::downgrade(&session.state);

        // 直接 drop 会话（不调用 stop()），验证子进程与入站泵/State 引用环完全释放。
        drop(session);

        tokio::time::timeout(Duration::from_secs(3), async {
            while rx.recv().await.is_some() {}
        })
        .await
        .expect("drop 后 CodexState 与后台泵必须在有界时间内彻底退出");

        assert!(
            weak_state.upgrade().is_none(),
            "CodexState 不得残留强引用环"
        );
        let alive = std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        assert!(!alive, "drop 后 Codex 子进程 PID {pid} 必须已终止");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stop_detach_and_failed_install_leave_no_live_conn_for_drop_kill() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct SpyProc {
            killed: AtomicBool,
        }
        impl crate::session_kit::LiveProcess for SpyProc {
            fn is_closed(&self) -> bool {
                false
            }
            fn is_writable(&self) -> bool {
                !self.is_closed()
            }
            fn pid(&self) -> Option<u32> {
                Some(424242)
            }
            fn abort_and_kill_sync(&self) {
                self.killed.store(true, Ordering::SeqCst);
            }
            async fn shutdown(&self) {}
        }

        let (events, _rx) = mpsc::unbounded_channel();
        let flags = TurnFlags::default();
        let slot: ConnSlot<SpyProc> = ConnSlot::default();
        let p1 = Arc::new(SpyProc {
            killed: AtomicBool::new(false),
        });
        slot.install_and_notify(Arc::clone(&p1), &flags, &events)
            .await
            .expect("install p1");
        assert!(
            slot.detach_if_and_shutdown(|c| Arc::ptr_eq(c, &p1), &events, &flags)
                .await
        );
        assert!(slot.abort_and_kill_sync(false).is_none());
        assert!(
            !p1.killed.load(Ordering::SeqCst),
            "摘槽后 Drop 不得误杀旧 PID"
        );

        let p2 = Arc::new(SpyProc {
            killed: AtomicBool::new(false),
        });
        slot.install_and_notify(Arc::clone(&p2), &flags, &events)
            .await
            .expect("install p2");
        let turn_gen = flags.try_begin_turn().expect("begin");
        assert!(slot.bind_turn(&p2, &flags, turn_gen).await.is_some());
        assert!(
            slot.detach_for_turn_and_shutdown(&flags, turn_gen, &events)
                .await
        );
        assert!(slot.abort_and_kill_sync(false).is_none());
        assert!(
            !p2.killed.load(Ordering::SeqCst),
            "按轮摘槽后 Drop 不得误杀旧 PID"
        );

        let p3 = Arc::new(SpyProc {
            killed: AtomicBool::new(false),
        });
        slot.install_and_notify(Arc::clone(&p3), &flags, &events)
            .await
            .expect("install p3");
        slot.shutdown().await;
        assert!(slot.abort_and_kill_sync(false).is_none());
        assert!(
            !p3.killed.load(Ordering::SeqCst),
            "stop/shutdown 后 Drop 不得误杀"
        );

        flags.mark_stopped();
        let p4 = Arc::new(SpyProc {
            killed: AtomicBool::new(false),
        });
        assert!(
            slot.install_and_notify(Arc::clone(&p4), &flags, &events)
                .await
                .is_err()
        );
        assert!(slot.abort_and_kill_sync(false).is_none());
        assert!(
            !p4.killed.load(Ordering::SeqCst),
            "安装失败后 Drop 不得误杀"
        );

        // 在任未摘槽连接在同步兜底时必须被强杀一次且随后清空。
        let flags2 = TurnFlags::default();
        let p5 = Arc::new(SpyProc {
            killed: AtomicBool::new(false),
        });
        slot.install_and_notify(Arc::clone(&p5), &flags2, &events)
            .await
            .expect("install p5");
        assert!(slot.abort_and_kill_sync(false).is_some());
        assert!(p5.killed.load(Ordering::SeqCst));
        assert!(slot.abort_and_kill_sync(false).is_none());
    }
}
