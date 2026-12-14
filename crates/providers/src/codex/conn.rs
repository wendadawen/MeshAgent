//! Codex 常驻连接管理：握手、thread 新建/恢复与服务端通知/反向审批/提问分派。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mesh_protocol::{ApprovalDecision, ErrorPayload, ExternalMcpServer, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::warn;

use crate::codex::launch::build_codex_launch;
use crate::codex::map::{
    approval_cancel_reply, approval_policy, approval_reply, build_thread_params,
    parse_approval_request, parse_user_question,
};
use crate::codex::stream::CodexTurnStream;
use crate::codex::usage::CodexUsageTracker;
use crate::process::utf8_path;
use crate::session_kit::{
    ConnClosed, ConnSlot, LiveProcess, PendingMap, TurnFlags, emit_turn_finished, on_conn_closed,
    publish_external_id,
};
use crate::stdio::jsonrpc::{JsonRpcClient, RpcFailure, RpcInbound};
use crate::traits::{DriverEvent, ProviderError};

const INIT_TIMEOUT: Duration = Duration::from_secs(20);
const THREAD_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct PendingApproval {
    pub rpc: Arc<JsonRpcClient>,
    pub rpc_id: Value,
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
    pub permission: Mutex<PermissionMode>,
    pub conn: ConnSlot<LiveCodex>,
    /// 串行化初始化握手，绝不持 `conn` 锁跨越 20-50 秒启动，确保 `stop()`/`process_status()` 即时响应。
    pub ready_gate: Mutex<()>,
    pub approvals: PendingMap<PendingApproval>,
    pub questions: PendingMap<PendingQuestion>,
    pub active_turn_id: Mutex<Option<String>>,
    pub start_gate: Mutex<Option<super::routing::EarlyNotifications>>,
    pub usage_tracker: Mutex<CodexUsageTracker>,
    pub turn_stream: Mutex<CodexTurnStream>,
    pub flags: TurnFlags,
    /// 是否正在执行显式手动压缩（`/compact`），用于捕获无 `turn.id` 回执的首条压缩事件。
    pub compacting: AtomicBool,
}

impl CodexState {
    pub(super) async fn ensure_ready(self: &Arc<Self>) -> Result<Arc<LiveCodex>, ProviderError> {
        let _ready = self.ready_gate.lock().await;
        self.flags.ensure_running()?;
        if let Some(existing) = self.conn.get_alive().await {
            return Ok(existing);
        }

        let (args, extra_env) = build_codex_launch(&self.mcp_servers, self.auto_compact_tokens);
        let cwd_text = utf8_path(&self.cwd)?;
        let init_params = json!({
            "clientInfo": { "name": "meshagent", "version": env!("CARGO_PKG_VERSION") },
            "capabilities": {}
        });
        let (rpc, _, guard) = JsonRpcClient::launch_with_init(
            &self.bin,
            &args,
            &self.cwd,
            &extra_env,
            init_params,
            INIT_TIMEOUT,
            |rpc, inbound_rx| {
                tokio::spawn(pump_inbound(Arc::clone(self), rpc, inbound_rx));
            },
        )
        .await?;
        let _ = rpc.notify("initialized", json!({})).await;

        let model = self.model.lock().await.clone();
        let policy = approval_policy(*self.permission.lock().await);
        let saved_id = self.external_id.lock().await.clone();
        let (thread_id, reset_reason) = match open_or_resume_thread(
            &rpc,
            saved_id,
            &cwd_text,
            &model,
            policy,
            self.system_prompt.as_deref(),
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
        let mut gate = self.start_gate.lock().await;
        let Some(cancelled) = self.flags.finish_turn(turn_gen) else {
            return;
        };
        *gate = None;
        self.compacting.store(false, Ordering::SeqCst);
        *self.active_turn_id.lock().await = None;
        self.turn_stream.lock().await.reset();
        let usage = self.usage_tracker.lock().await.finish_turn();
        let pending = self.take_pending().await;
        emit_turn_finished(&self.events, cancelled, ok, interrupted, error, usage);
        drop(gate);
        Self::reply_cancelled(pending).await;
    }

    /// 锁内摘下旧轮请求；写管道必须在释放开轮锁之后。
    pub(super) async fn take_pending(&self) -> (Vec<PendingApproval>, Vec<PendingQuestion>) {
        (self.approvals.drain().await, self.questions.drain().await)
    }

    pub(super) async fn reply_cancelled(
        (approvals, questions): (Vec<PendingApproval>, Vec<PendingQuestion>),
    ) {
        for item in approvals {
            let _ = item
                .rpc
                .reply_ok(item.rpc_id, approval_cancel_reply())
                .await;
        }
        for q in questions {
            let _ = q.rpc.reply_ok(q.rpc_id, json!({ "answers": {} })).await;
        }
    }
}

async fn open_or_resume_thread(
    rpc: &JsonRpcClient,
    saved_id: Option<String>,
    cwd: &str,
    model: &str,
    policy: &str,
    developer_instructions: Option<&str>,
) -> Result<(String, Option<String>), ProviderError> {
    let mut reset_reason = None;
    if let Some(existing_id) = saved_id {
        let params = build_thread_params(
            Some(&existing_id),
            cwd,
            model,
            policy,
            developer_instructions,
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
                warn!("Codex thread/resume 失败，回退新建会话: {err}");
                reset_reason = Some(format!("Codex 续聊失败已重建会话: {err}"));
            }
            Err(err) => return Err(err.into()),
        }
    }
    let params = build_thread_params(None, cwd, model, policy, developer_instructions);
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
                on_conn_closed(
                    &state.conn,
                    |cur| Arc::ptr_eq(&cur.rpc, &rpc),
                    closed,
                    |turn_gen, interrupted, error| {
                        state.finish_turn(turn_gen, false, interrupted, error)
                    },
                )
                .await;
                break;
            }
        }
    }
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
    let Some(parsed) = parse_approval_request(method, params) else {
        let _ = rpc
            .reply_error(rpc_id, -32601, &format!("客户端未实现方法: {method}"))
            .await;
        return;
    };
    if *state.permission.lock().await == PermissionMode::Auto {
        let reply = if active() {
            approval_reply(ApprovalDecision::Allow)
        } else {
            approval_cancel_reply()
        };
        let _ = rpc.reply_ok(rpc_id, reply).await;
        return;
    }
    let Some(approval_id) = state
        .approvals
        .insert_if(
            active,
            PendingApproval {
                rpc: Arc::clone(rpc),
                rpc_id: rpc_id.clone(),
            },
        )
        .await
    else {
        let _ = rpc.reply_ok(rpc_id, approval_cancel_reply()).await;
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
