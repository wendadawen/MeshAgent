//! Codex 常驻连接管理：握手、thread 新建/恢复、轮次收尾与失效连接摘槽。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use mesh_protocol::{ErrorPayload, ExternalMcpServer, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::warn;

use crate::codex::elicitation::{CodexApprovalKind, reply_for_cancel};
use crate::codex::inbound::pump_inbound;
use crate::codex::launch::build_codex_launch;
use crate::codex::map::{approval_policy, build_thread_params};
use crate::codex::quota::CodexQuotaCache;
use crate::codex::stream::CodexTurnStream;
use crate::codex::usage::CodexUsageTracker;
use crate::process::utf8_path;
use crate::redact::{build_mcp_redactor, redact_mcp_secrets};
use crate::session_kit::{
    ConnSlot, DetachedConn, LiveProcess, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags,
    emit_turn_finished, publish_external_id,
};
use crate::stdio::jsonrpc::{JsonRpcClient, JsonRpcLaunch, RpcFailure};
use crate::traits::{DriverEvent, ProviderError};

const INIT_TIMEOUT: Duration = Duration::from_secs(20);
const THREAD_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct PendingApproval {
    pub rpc: Arc<JsonRpcClient>,
    pub rpc_id: Value,
    pub kind: CodexApprovalKind,
}

pub(super) struct PendingQuestion {
    pub rpc: Arc<JsonRpcClient>,
    pub rpc_id: Value,
    pub question_keys: Vec<String>,
}

pub(super) struct LiveCodex {
    pub rpc: Arc<JsonRpcClient>,
    pub thread_id: String,
}

impl LiveProcess for LiveCodex {
    fn is_closed(&self) -> bool {
        self.rpc.is_closed()
    }

    fn pid(&self) -> Option<u32> {
        self.rpc.pid()
    }

    async fn shutdown(&self) {
        self.rpc.shutdown().await;
    }
}

pub(super) struct CodexState {
    pub bin: PathBuf,
    pub cwd: PathBuf,
    pub mcp_servers: Vec<ExternalMcpServer>,
    pub auto_compact_tokens: Option<u64>,
    pub system_prompt: Option<String>,
    pub events: mpsc::UnboundedSender<DriverEvent>,
    pub external_id: Mutex<Option<String>>,
    pub model: Mutex<String>,
    pub effort: Mutex<Option<String>>,
    pub fast: Mutex<bool>,
    pub permission: Mutex<PermissionMode>,
    pub conn: ConnSlot<LiveCodex>,
    /// 串行化初始化握手与失效摘槽，绝不持 `conn` 锁跨越 20-50 秒启动，确保 `stop()`/`process_status()` 即时响应。
    pub ready_gate: Mutex<()>,
    /// 串行化 `thread/settings/update` 发送，防止并发切换 `fast` 乱序覆盖服务端档位。
    pub settings_gate: Mutex<()>,
    pub approvals: PendingMap<PendingApproval>,
    pub questions: PendingMap<PendingQuestion>,
    pub active_turn_id: Mutex<Option<String>>,
    pub start_gate: Mutex<Option<super::routing::EarlyNotifications>>,
    pub usage_tracker: Mutex<CodexUsageTracker>,
    pub turn_stream: Mutex<CodexTurnStream>,
    pub quota_cache: Arc<CodexQuotaCache>,
    pub flags: TurnFlags,
    /// 是否已发包并处于显式手动压缩（`/compact`），仅在排空旧入站通知后置位。
    pub compacting: AtomicBool,
    /// 原生打断回执成功后的兜底强停宽限期（毫秒）。
    pub cancel_grace_ms: AtomicU64,
}

impl CodexState {
    pub(super) async fn ensure_ready(self: &Arc<Self>) -> Result<Arc<LiveCodex>, ProviderError> {
        let _ready = self.ready_gate.lock().await;
        self.flags.ensure_running()?;
        if let Some(existing) = self.conn.get_alive().await {
            return Ok(existing);
        }

        let launch = build_codex_launch(&self.mcp_servers, self.auto_compact_tokens)?;
        let cwd_text = utf8_path(&self.cwd)?;
        let init_params = json!({
            "clientInfo": { "name": "meshagent", "version": env!("CARGO_PKG_VERSION") },
            "capabilities": {}
        });
        let (rpc, _, guard) = JsonRpcClient::launch_with_init(
            JsonRpcLaunch {
                bin: &self.bin,
                args: &launch.args,
                cwd: &self.cwd,
                env: &launch.extra_env,
                init_params,
                timeout: INIT_TIMEOUT,
                redactor: Some(build_mcp_redactor(&self.mcp_servers)),
            },
            |rpc, inbound_rx| {
                tokio::spawn(pump_inbound(Arc::clone(self), rpc, inbound_rx));
            },
        )
        .await?;
        let _ = rpc.notify("initialized", json!({})).await;

        // 打开或恢复线程前先清零旧线程用量基线，避免 `conn.install` 后立即到达的 `tokenUsage` 被覆盖。
        self.usage_tracker.lock().await.reset_thread();

        let model = self.model.lock().await.clone();
        let fast = *self.fast.lock().await;
        let policy = approval_policy(*self.permission.lock().await);
        let saved_id = self.external_id.lock().await.clone();
        let (thread_id, reset_reason) = match open_or_resume_thread(
            &rpc,
            OpenThreadReq {
                saved_id,
                cwd: &cwd_text,
                model: &model,
                policy,
                developer_instructions: self.system_prompt.as_deref(),
                fast,
                mcp_servers: &self.mcp_servers,
            },
        )
        .await
        {
            Ok(pair) => pair,
            Err(err) => {
                rpc.shutdown().await;
                guard.disarm();
                return Err(err);
            }
        };

        let live = Arc::new(LiveCodex {
            rpc: Arc::clone(&rpc),
            thread_id: thread_id.clone(),
        });
        self.conn
            .install_and_notify(Arc::clone(&live), &self.flags, &self.events)
            .await?;
        guard.disarm();

        if let Some(reason) = reset_reason {
            let reason = redact_mcp_secrets(&reason, &self.mcp_servers);
            let _ = self.events.send(DriverEvent::SessionReset { reason });
        }
        publish_external_id(&self.external_id, &self.events, thread_id).await;
        Ok(live)
    }

    pub(super) async fn finish_turn(
        &self,
        turn_gen: u64,
        ok: bool,
        interrupted: bool,
        error: Option<ErrorPayload>,
    ) {
        self.finish_turn_inner(turn_gen, None, ok, interrupted, error)
            .await;
    }

    pub(super) async fn finish_turn_for_conn(
        &self,
        turn_gen: u64,
        rpc: &Arc<JsonRpcClient>,
        ok: bool,
        interrupted: bool,
        error: Option<ErrorPayload>,
    ) {
        self.finish_turn_inner(turn_gen, Some(rpc), ok, interrupted, error)
            .await;
    }

    async fn finish_turn_inner(
        &self,
        turn_gen: u64,
        rpc: Option<&Arc<JsonRpcClient>>,
        ok: bool,
        interrupted: bool,
        error: Option<ErrorPayload>,
    ) {
        let mut gate = self.start_gate.lock().await;
        let Some(cancelled) = self.flags.finish_turn(turn_gen) else {
            return;
        };
        let early_requests = gate
            .take()
            .map(super::routing::EarlyNotifications::into_requests)
            .unwrap_or_default();
        self.compacting.store(false, Ordering::SeqCst);
        *self.active_turn_id.lock().await = None;
        self.turn_stream.lock().await.reset();
        let usage = self.usage_tracker.lock().await.finish_turn();
        let pending = self.take_pending(rpc).await;
        emit_turn_finished(&self.events, cancelled, ok, interrupted, error, usage);
        drop(gate);
        let _ = tokio::time::timeout(STOP_DRAIN_TIMEOUT, async {
            Self::reply_cancelled(pending).await;
            for (req_rpc, id) in early_requests {
                if !req_rpc.is_closed() {
                    let _ = req_rpc
                        .reply_error(id, -32602, "请求所属会话轮次已结束")
                        .await;
                }
            }
        })
        .await;
    }

    /// 锁内摘下待决审批与提问（`rpc` 为 `Some` 时按连接隔离）；写管道必须在释放开轮锁之后。
    pub(super) async fn take_pending(
        &self,
        rpc: Option<&Arc<JsonRpcClient>>,
    ) -> (Vec<PendingApproval>, Vec<PendingQuestion>) {
        (
            self.approvals
                .drain_matching(rpc, |item, target| Arc::ptr_eq(&item.rpc, target))
                .await,
            self.questions
                .drain_matching(rpc, |item, target| Arc::ptr_eq(&item.rpc, target))
                .await,
        )
    }

    pub(super) async fn reply_cancelled(
        (approvals, questions): (Vec<PendingApproval>, Vec<PendingQuestion>),
    ) {
        for item in approvals {
            let _ = item
                .rpc
                .reply_ok(item.rpc_id, reply_for_cancel(&item.kind))
                .await;
        }
        for q in questions {
            let _ = q.rpc.reply_ok(q.rpc_id, json!({ "answers": {} })).await;
        }
    }

    /// 清理失效的 `thread_id` 并按需发出一次脱敏后的 `SessionReset`（防 `error` 与 `turn/completed` 重复触发）。
    pub(super) async fn clear_thread_and_emit_reset(&self, reason: String) {
        *self.external_id.lock().await = None;
        if self.turn_stream.lock().await.claim_reset_emitted() {
            let reason = redact_mcp_secrets(&reason, &self.mcp_servers);
            let _ = self.events.send(DriverEvent::SessionReset { reason });
        }
    }

    /// 经 `ready_gate` 串行摘下已失效连接，持锁原子捕获归属该连接的活跃轮号，并按需清理 `external_id` / 广播一次脱敏 `SessionReset`。
    /// 必须在 `finish_turn` 之前调用，确保下一轮入口放开时绝不会复用已损坏线程，且绝不在释锁后再读取全局 `flags.current()`。
    pub(super) async fn detach_stale_for_reset(
        &self,
        rpc: &Arc<JsonRpcClient>,
        reset_reason: Option<String>,
    ) -> Option<(DetachedConn<LiveCodex>, Option<u64>)> {
        let _ready = self.ready_gate.lock().await;
        let detached = self.conn.take_if(|cur| Arc::ptr_eq(&cur.rpc, rpc)).await?;
        let bound_turn = self.flags.current_for_conn(detached.generation());
        if let Some(reason) = reset_reason {
            self.clear_thread_and_emit_reset(reason).await;
        } else {
            *self.external_id.lock().await = None;
        }
        Some((detached, bound_turn))
    }
}

struct OpenThreadReq<'a> {
    saved_id: Option<String>,
    cwd: &'a str,
    model: &'a str,
    policy: &'a str,
    developer_instructions: Option<&'a str>,
    fast: bool,
    mcp_servers: &'a [ExternalMcpServer],
}

async fn open_or_resume_thread(
    rpc: &JsonRpcClient,
    req: OpenThreadReq<'_>,
) -> Result<(String, Option<String>), ProviderError> {
    let mut reset_reason = None;
    if let Some(existing_id) = req.saved_id {
        let params = build_thread_params(
            Some(&existing_id),
            req.cwd,
            req.model,
            req.policy,
            req.developer_instructions,
            req.fast,
        );
        match rpc
            .call_detailed("thread/resume", params, Some(THREAD_TIMEOUT))
            .await
        {
            Ok(result) => {
                if result.pointer("/thread/id").and_then(Value::as_str) != Some(&existing_id) {
                    return Err(ProviderError::Process(
                        "恢复的 Codex 线程与当前会话不符".into(),
                    ));
                }
                return Ok((existing_id, None));
            }
            Err(RpcFailure::Remote(err)) if !rpc.is_closed() => {
                let redacted = redact_mcp_secrets(&err.to_string(), req.mcp_servers);
                warn!("Codex thread/resume 失败，回退新建会话: {redacted}");
                reset_reason = Some(format!("Codex 续聊失败已重建会话: {redacted}"));
            }
            Err(err) => return Err(err.into()),
        }
    }
    let params = build_thread_params(
        None,
        req.cwd,
        req.model,
        req.policy,
        req.developer_instructions,
        req.fast,
    );
    let res = rpc
        .call("thread/start", params, Some(THREAD_TIMEOUT))
        .await?;
    let tid = res
        .get("thread")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ProviderError::Process("Codex thread/start 未返回 thread.id".into()))?;
    Ok((tid, reset_reason))
}

#[cfg(test)]
#[path = "conn_tests.rs"]
mod tests;
