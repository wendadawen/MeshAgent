//! Codex `DriverSession` 实现：后台预热、轮次执行、图片与推理强度透传、提问/审批回包与原生打断。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, watch};
use tracing::debug;

use crate::codex::conn::CodexState;
use crate::codex::elicitation::reply_for_decision;
use crate::codex::map::build_turn_input;
use crate::codex::quota::CodexQuotaCache;
use crate::codex::stream::CodexTurnStream;
#[cfg(test)]
use crate::codex::turn::run_compact_with_live;
use crate::codex::turn::{interrupt_live_turn, run_compact, run_turn};
use crate::codex::usage::CodexUsageTracker;
use crate::redact::redact_mcp_secrets;
use crate::session_kit::{ConnSlot, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags, trim_non_empty};
use crate::stdio::jsonrpc::RpcFailure;
use crate::traits::{
    DriverEvent, DriverProcessStatus, DriverSession, ProviderError, SessionLaunchSpec, TurnInput,
};

const DEFAULT_CANCEL_GRACE_MS: u64 = 5_000;

pub(crate) struct CodexSession {
    pub(super) state: Arc<CodexState>,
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
            effort: Mutex::new(trim_non_empty(spec.effort.as_deref())),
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
            live_pid: std::sync::atomic::AtomicU32::new(0),
        });

        let warm = Arc::downgrade(&state);
        tokio::spawn(async move {
            let Some(warm) = warm.upgrade() else {
                return;
            };
            if warm.flags.is_stopped() {
                return;
            }
            if let Err(err) = warm.ensure_ready().await {
                debug!(
                    "Codex 后台预热未就绪，将在首轮发送时重试: {}",
                    redact_mcp_secrets(&err.to_string(), &warm.mcp_servers)
                );
            }
        });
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
        _thinking: bool,
        context_tier: Option<&str>,
    ) -> Result<(), ProviderError> {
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
        *self.state.model.lock().await = model.trim().to_string();
        *self.state.effort.lock().await = cleaned_effort;
        let prev_fast = {
            let mut guard = self.state.fast.lock().await;
            let prev = *guard;
            *guard = fast;
            prev
        };
        if prev_fast != fast {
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
            let pid = self.state.live_pid.swap(0, Ordering::SeqCst);
            if pid > 1 && pid <= i32::MAX as u32 {
                mesh_execution::kill_process_group_now(pid);
            }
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
}
