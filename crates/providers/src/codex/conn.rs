//! Codex 常驻连接管理：握手、thread 新建/恢复与服务端通知/反向审批/提问分派。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use mesh_protocol::{ApprovalDecision, ErrorCode, ErrorPayload, ExternalMcpServer, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::warn;

use crate::codex::elicitation::{
    CodexApprovalKind, mcp_elicitation_cancel_reply, parse_mcp_elicitation_request,
    parse_permissions_request, reply_for_cancel, reply_for_decision,
};
use crate::codex::launch::build_codex_launch;
use crate::codex::map::{
    approval_policy, build_thread_params, parse_approval_request, parse_user_question,
};
use crate::codex::quota::CodexQuotaCache;
use crate::codex::stream::CodexTurnStream;
use crate::codex::usage::CodexUsageTracker;
use crate::process::{redact_mcp_secrets, utf8_path};
use crate::redact::build_mcp_redactor;
use crate::session_kit::{
    ConnClosed, ConnSlot, DetachedConn, LiveProcess, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags,
    emit_turn_finished, on_conn_closed, publish_external_id,
};
use crate::stdio::jsonrpc::{JsonRpcClient, JsonRpcLaunch, RpcFailure, RpcInbound};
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
    /// 是否正在执行显式手动压缩（`/compact`），用于捕获无 `turn.id` 回执的首条压缩事件。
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
        self.conn.install(Arc::clone(&live), &self.flags).await?;
        guard.disarm();
        self.usage_tracker.lock().await.reset_thread();

        if let Some(reason) = reset_reason {
            let reason = redact_mcp_secrets(&reason, &self.mcp_servers);
            let _ = self.events.send(DriverEvent::SessionReset { reason });
        }
        publish_external_id(&self.external_id, &self.events, thread_id).await;
        let _ = self
            .events
            .send(DriverEvent::ProcessStateChanged { alive: true });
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

    /// 主动摘除并关闭指定 `LiveCodex` 连接（若已被替换则仅关闭该旧连接本身）。
    pub(super) async fn detach_live(&self, live: &Arc<LiveCodex>) {
        if !self
            .conn
            .detach_if_and_shutdown(|cur| Arc::ptr_eq(cur, live), &self.events, &self.flags)
            .await
        {
            live.rpc.shutdown().await;
        }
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

/// 收到 `thread/closed` 通知时先在 `ready_gate` 下摘槽并原子捕获归属该 `rpc` 的轮号，再清 `external_id` / 收口轮次 / 关停旧连接。
pub(super) async fn handle_thread_closed(state: &CodexState, rpc: &Arc<JsonRpcClient>) {
    let reason = "Codex 线程已被服务端关闭，已重置以便下轮重建".to_string();
    let Some((detached, bound_turn)) = state.detach_stale_for_reset(rpc, Some(reason)).await else {
        return;
    };
    if let Some(turn_gen) = bound_turn {
        let err = ErrorPayload::new(
            ErrorCode::AgentConnection,
            "Codex 线程已关闭，本轮已结束，请重新发送消息",
        );
        state
            .finish_turn_for_conn(turn_gen, rpc, false, false, Some(err))
            .await;
    } else {
        let _gate = state.start_gate.lock().await;
        if !state.flags.is_active() {
            state.usage_tracker.lock().await.reset_thread();
            state.turn_stream.lock().await.reset();
        }
        let pending = state.take_pending(Some(rpc)).await;
        drop(_gate);
        CodexState::reply_cancelled(pending).await;
    }
    state
        .conn
        .shutdown_detached(detached, &state.events, &state.flags)
        .await;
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

pub(super) async fn pump_inbound(
    state: Arc<CodexState>,
    rpc: Arc<JsonRpcClient>,
    mut rx: mpsc::Receiver<RpcInbound>,
) {
    while let Some(msg) = rx.recv().await {
        match msg {
            RpcInbound::Notification { method, params } => {
                super::routing::route_notification(&state, &rpc, method, params).await;
            }
            RpcInbound::Request { id, method, params } => {
                super::routing::route_request(&state, &rpc, id, method, params).await;
            }
            RpcInbound::Barrier(ack) => {
                let _ = ack.send(());
            }
            RpcInbound::Closed { stderr } => {
                let closed = ConnClosed {
                    driver: "Codex",
                    stderr: &stderr,
                    mcp_servers: &state.mcp_servers,
                    flags: &state.flags,
                    events: &state.events,
                };
                let owned = on_conn_closed(
                    &state.conn,
                    |cur| Arc::ptr_eq(&cur.rpc, &rpc),
                    closed,
                    |turn_gen, interrupted, error| {
                        state.finish_turn_for_conn(turn_gen, &rpc, false, interrupted, error)
                    },
                )
                .await;
                let pending = state.take_pending(Some(&rpc)).await;
                CodexState::reply_cancelled(pending).await;
                if !owned {
                    rpc.shutdown().await;
                }
                break;
            }
        }
    }
    rpc.mark_inbound_drained();
}

pub(super) async fn handle_server_request(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    rpc_id: Value,
    method: &str,
    params: &Value,
    turn_gen: u64,
) {
    let active = || state.flags.running(turn_gen);
    if method == "item/tool/requestUserInput"
        && let Some(q) = parse_user_question(params)
    {
        let Some(question_id) = state
            .questions
            .insert_if(
                active,
                PendingQuestion {
                    rpc: Arc::clone(rpc),
                    rpc_id: rpc_id.clone(),
                    question_keys: q.keys,
                },
            )
            .await
        else {
            let _ = rpc.reply_ok(rpc_id, json!({"answers": {}})).await;
            return;
        };
        let _ = state.events.send(DriverEvent::QuestionRequested {
            question_id,
            items: q.items,
            deferred: false,
        });
        return;
    }
    if method == "mcpServer/elicitation/request" {
        let (parsed, accept_reply) = parse_mcp_elicitation_request(params);
        let Some(accept_reply) = accept_reply else {
            warn!("Codex MCP Elicitation 无法自动交互，返回 cancel");
            let _ = rpc.reply_ok(rpc_id, mcp_elicitation_cancel_reply()).await;
            return;
        };
        let kind = CodexApprovalKind::McpElicitation { accept_reply };
        dispatch_approval(state, rpc, rpc_id, parsed, kind, active).await;
        return;
    }
    if method == "item/permissions/requestApproval" {
        let (parsed, requested) = parse_permissions_request(params);
        let kind = CodexApprovalKind::Permissions { requested };
        dispatch_approval(state, rpc, rpc_id, parsed, kind, active).await;
        return;
    }
    let Some(parsed) = parse_approval_request(method, params) else {
        let _ = rpc
            .reply_error(rpc_id, -32601, &format!("客户端未实现方法: {method}"))
            .await;
        return;
    };
    dispatch_approval(
        state,
        rpc,
        rpc_id,
        parsed,
        CodexApprovalKind::Standard,
        active,
    )
    .await;
}

async fn dispatch_approval(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    rpc_id: Value,
    parsed: crate::codex::map::ParsedCodexApproval,
    kind: CodexApprovalKind,
    active: impl FnOnce() -> bool,
) {
    if *state.permission.lock().await == PermissionMode::Auto {
        let reply = if active() {
            reply_for_decision(&kind, ApprovalDecision::Allow)
        } else {
            reply_for_cancel(&kind)
        };
        let _ = rpc.reply_ok(rpc_id, reply).await;
        return;
    }
    let cancel_reply = reply_for_cancel(&kind);
    let Some(approval_id) = state
        .approvals
        .insert_if(
            active,
            PendingApproval {
                rpc: Arc::clone(rpc),
                rpc_id: rpc_id.clone(),
                kind,
            },
        )
        .await
    else {
        let _ = rpc.reply_ok(rpc_id, cancel_reply).await;
        return;
    };
    let _ = state.events.send(DriverEvent::ApprovalRequested {
        approval_id,
        tool_name: parsed.tool_name,
        summary: parsed.summary,
        detail: parsed.detail,
    });
}

#[cfg(test)]
#[path = "conn_tests.rs"]
mod tests;
