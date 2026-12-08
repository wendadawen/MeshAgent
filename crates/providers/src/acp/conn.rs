//! ACP 常驻连接管理：握手初始化、会话加载/新建、模型同步与入站事件/审批分派。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mesh_protocol::{ApprovalDecision, ExternalMcpServer, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::warn;
use uuid::Uuid;

use crate::acp::AcpAdapter;
use crate::acp::map::{
    AcpModel, cancelled_outcome, find_exact_available_model, map_mcp_servers,
    map_session_update_with_state, parse_available_models, parse_permission_request,
    permission_outcome,
};
use crate::process::{redact_mcp_secrets, utf8_path};
use crate::question::{parse_numbered_question_text, parse_structured_questions};
use crate::stdio::jsonrpc::{JsonRpcClient, RpcInbound};
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, ProviderError};

const INIT_TIMEOUT: Duration = Duration::from_secs(20);
const SESSION_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) struct PendingAcpAsk {
    pub raw_questions: Option<Vec<Value>>,
    pub text: String,
}

pub(super) struct PendingApproval {
    pub rpc: Arc<JsonRpcClient>,
    pub rpc_id: Value,
    pub allow_option_id: Option<String>,
    pub deny_option_id: Option<String>,
}

pub(super) struct LiveConn {
    pub rpc: Arc<JsonRpcClient>,
    pub session_id: String,
    available_models: Vec<AcpModel>,
    applied_model: Mutex<Option<String>>,
}

pub(super) struct DesiredModel {
    pub model: String,
    pub effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
    pub context_tier: Option<String>,
}

pub(super) struct AcpState<A: AcpAdapter> {
    pub adapter: Arc<A>,
    pub cwd: PathBuf,
    pub mcp_servers: Vec<ExternalMcpServer>,
    pub events: mpsc::UnboundedSender<DriverEvent>,
    pub external_id: Mutex<Option<String>>,
    pub desired_model: Mutex<DesiredModel>,
    /// 跨重连缓存上次从 `session/new` 获取的模型目录，供 `session/load` 未返回 `availableModels` 时兜底。
    pub known_models: Mutex<Vec<AcpModel>>,
    pub permission: Mutex<PermissionMode>,
    pub conn: Mutex<Option<Arc<LiveConn>>>,
    /// 串行化初始化握手，绝不持 `conn` 锁跨越启动，确保 `stop()`/`interrupt()`/`process_status()` 即时响应。
    pub ready_gate: Mutex<()>,
    pub approvals: Mutex<HashMap<String, PendingApproval>>,
    /// 记录本轮尚未结束的 ACP `ask_question` / `AskQuestion` 工具调用（供 Agy/Cursor 回合结束时生成可点击提问卡）。
    pub pending_asks: Mutex<HashMap<String, PendingAcpAsk>>,
    pub turn_active: AtomicBool,
    pub forward_updates: AtomicBool,
    pub cancelled: AtomicBool,
    pub stopped: AtomicBool,
    /// 记录本连接在 `Auto` 模式下是否曾回复过 `allow_always`；切回 `Ask` 时重启连接防永久放行残留。
    pub used_allow_always: AtomicBool,
}

impl<A: AcpAdapter> AcpState<A> {
    /// 若此前 Auto 模式下曾发过 `allow_always` 且当前已切回 `Ask` 并处于空闲态，重启底层连接清除永久放行缓存。
    pub(super) async fn reset_if_ask_after_allow_always(&self) {
        if *self.permission.lock().await == PermissionMode::Ask
            && !self.turn_active.load(Ordering::SeqCst)
            && self.used_allow_always.swap(false, Ordering::SeqCst)
            && let Some(live) = self.conn.lock().await.take()
        {
            live.rpc.shutdown().await;
        }
    }

    /// 确保常驻 ACP 子进程存活且会话已就绪；若意外退出则自动拉起并 `session/load` 恢复。
    pub(super) async fn ensure_ready(self: &Arc<Self>) -> Result<Arc<LiveConn>, ProviderError> {
        let _ready = self.ready_gate.lock().await;
        if self.stopped.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        if let Some(existing) = self.conn.lock().await.as_ref()
            && !existing.rpc.is_closed()
        {
            return Ok(Arc::clone(existing));
        }

        let (bin, args) = self.adapter.launch_command()?;
        let cwd_text = utf8_path(&self.cwd)?;
        let (channel, raw_rx) = NdjsonChannel::spawn(&bin, &args, &self.cwd, &[])?;
        let (rpc, inbound_rx) = JsonRpcClient::new(channel, raw_rx);
        let rpc = Arc::new(rpc);

        let state_for_inbound = Arc::clone(self);
        let rpc_for_inbound = Arc::clone(&rpc);
        tokio::spawn(async move {
            pump_inbound(state_for_inbound, rpc_for_inbound, inbound_rx).await;
        });

        let init = rpc
            .call(
                "initialize",
                json!({ "protocolVersion": 1, "clientCapabilities": {} }),
                Some(INIT_TIMEOUT),
            )
            .await;
        if let Err(err) = init {
            rpc.shutdown().await;
            return Err(err);
        }

        let mcp_json = map_mcp_servers(&self.mcp_servers);
        let saved_id = self.external_id.lock().await.clone();
        let opened = open_or_load_session(&rpc, saved_id, &cwd_text, &mcp_json).await;
        let (session_id, session_res, reset_reason) = match opened {
            Ok(triple) => triple,
            Err(err) => {
                rpc.shutdown().await;
                return Err(err);
            }
        };

        let parsed_models = parse_available_models(&session_res);
        let available_models = if !parsed_models.is_empty() {
            *self.known_models.lock().await = parsed_models.clone();
            parsed_models
        } else {
            let known = self.known_models.lock().await.clone();
            if !known.is_empty() {
                known
            } else {
                self.adapter.cached_models().await
            }
        };
        let live = Arc::new(LiveConn {
            rpc: Arc::clone(&rpc),
            session_id: session_id.clone(),
            available_models,
            applied_model: Mutex::new(None),
        });
        if let Err(err) = self.sync_model(&live).await {
            rpc.shutdown().await;
            return Err(err);
        }
        {
            let mut guard = self.conn.lock().await;
            if self.stopped.load(Ordering::SeqCst) {
                drop(guard);
                rpc.shutdown().await;
                return Err(ProviderError::Process("会话已停止".into()));
            }
            *guard = Some(Arc::clone(&live));
        }

        if let Some(reason) = reset_reason {
            let _ = self.events.send(DriverEvent::SessionReset { reason });
        }
        let mut ext_guard = self.external_id.lock().await;
        let changed = ext_guard.as_deref() != Some(session_id.as_str());
        *ext_guard = Some(session_id.clone());
        drop(ext_guard);
        if changed {
            let _ = self.events.send(DriverEvent::ExternalId {
                external_id: session_id,
            });
        }

        let _ = self
            .events
            .send(DriverEvent::ProcessStateChanged { alive: true });
        Ok(live)
    }

    pub(super) async fn sync_model(&self, live: &LiveConn) -> Result<(), ProviderError> {
        let (requested, effort, fast, thinking, context_tier) = {
            let guard = self.desired_model.lock().await;
            (
                guard.model.clone(),
                guard.effort.clone(),
                guard.fast,
                guard.thinking,
                guard.context_tier.clone(),
            )
        };
        let req_trimmed = requested.trim();
        if req_trimmed.is_empty() || req_trimmed == "default" {
            return Ok(());
        }
        let resolved = self
            .adapter
            .resolve_model(
                req_trimmed,
                effort.as_deref(),
                fast,
                thinking,
                context_tier.as_deref(),
                &live.available_models,
            )
            .or_else(|| {
                live.available_models
                    .is_empty()
                    .then(|| req_trimmed.to_owned())
            });
        let Some(resolved) = resolved else {
            return Err(ProviderError::InvalidInput(format!(
                "ACP 服务端未提供匹配的模型变体: {req_trimmed}"
            )));
        };
        let mut applied = live.applied_model.lock().await;
        if applied.as_deref() == Some(resolved.as_str()) {
            return Ok(());
        }
        let set_res = live
            .rpc
            .call(
                "session/set_model",
                json!({ "sessionId": live.session_id, "modelId": resolved }),
                Some(CONTROL_TIMEOUT),
            )
            .await;
        if let Err(err) = set_res {
            let in_whitelist = live
                .available_models
                .iter()
                .any(|m| m.id.eq_ignore_ascii_case(&resolved));
            let fallback = (!in_whitelist)
                .then(|| {
                    find_exact_available_model(
                        req_trimmed,
                        effort.as_deref(),
                        fast,
                        thinking,
                        context_tier.as_deref(),
                        &live.available_models,
                    )
                })
                .flatten()
                .filter(|exact| !exact.eq_ignore_ascii_case(&resolved));
            if let Some(exact) = fallback {
                warn!(
                    requested = %resolved,
                    fallback = %exact,
                    "ACP 服务端拒绝参数重写模型，回退服务端声明原值: {err}"
                );
                live.rpc
                    .call(
                        "session/set_model",
                        json!({ "sessionId": live.session_id, "modelId": exact }),
                        Some(CONTROL_TIMEOUT),
                    )
                    .await
                    .map_err(|retry_err| {
                        ProviderError::Process(format!("ACP 切换模型 `{exact}` 失败: {retry_err}"))
                    })?;
            } else {
                return Err(ProviderError::Process(format!(
                    "ACP 切换模型 `{resolved}` 失败: {err}"
                )));
            }
        }
        *applied = Some(resolved);
        Ok(())
    }

    pub(super) async fn cancel_pending_approvals(&self) {
        let entries: Vec<PendingApproval> = {
            let mut map = self.approvals.lock().await;
            map.drain().map(|(_, item)| item).collect()
        };
        for item in entries {
            let _ = item.rpc.reply_ok(item.rpc_id, cancelled_outcome()).await;
        }
    }
}

async fn open_or_load_session(
    rpc: &JsonRpcClient,
    saved_id: Option<String>,
    cwd: &str,
    mcp_json: &Value,
) -> Result<(String, Value, Option<String>), ProviderError> {
    let mut reset_reason = None;
    if let Some(existing_id) = saved_id {
        match rpc
            .call(
                "session/load",
                json!({ "sessionId": existing_id, "cwd": cwd, "mcpServers": mcp_json }),
                Some(SESSION_TIMEOUT),
            )
            .await
        {
            Ok(res) => return Ok((existing_id, res, None)),
            Err(err) => {
                warn!("ACP session/load 失败，回退新建会话: {err}");
                reset_reason = Some(format!("ACP 续聊失败已重建会话: {err}"));
            }
        }
    }
    let res = rpc
        .call(
            "session/new",
            json!({ "cwd": cwd, "mcpServers": mcp_json }),
            Some(SESSION_TIMEOUT),
        )
        .await?;
    let sid = res
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ProviderError::Process("ACP session/new 未返回 sessionId".into()))?
        .to_string();
    Ok((sid, res, reset_reason))
}

async fn pump_inbound<A: AcpAdapter>(
    state: Arc<AcpState<A>>,
    rpc: Arc<JsonRpcClient>,
    mut rx: mpsc::Receiver<RpcInbound>,
) {
    let mut ignored_hooks = std::collections::HashSet::<String>::new();
    let mut started_tools = std::collections::HashSet::<String>::new();
    while let Some(msg) = rx.recv().await {
        match msg {
            RpcInbound::Notification { method, params } if method == "session/update" => {
                // 仅在活跃轮次中转发，避免 `session/load` 重放历史造成重复落库。
                if !state.forward_updates.load(Ordering::SeqCst) {
                    continue;
                }
                let mut already_started = true;
                if let Some(update) = params.get("update") {
                    let kind_tag = update
                        .get("sessionUpdate")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let call_id = update.get("toolCallId").and_then(Value::as_str);
                    if kind_tag == "tool_call" {
                        if update
                            .get("kind")
                            .and_then(Value::as_str)
                            .is_some_and(|k| k.starts_with("hook"))
                        {
                            if let Some(id) = call_id {
                                ignored_hooks.insert(id.to_owned());
                            }
                            continue;
                        }
                        if let Some(id) = call_id {
                            started_tools.insert(id.to_owned());
                            if is_ask_question_tool(update) {
                                let raw_questions = update
                                    .get("rawInput")
                                    .and_then(|r| r.get("questions"))
                                    .and_then(Value::as_array)
                                    .cloned();
                                state.pending_asks.lock().await.insert(
                                    id.to_owned(),
                                    PendingAcpAsk {
                                        raw_questions,
                                        text: String::new(),
                                    },
                                );
                            }
                        }
                    }
                    if kind_tag == "agent_message_chunk"
                        && let Some(chunk) = update
                            .get("content")
                            .and_then(|c| {
                                c.get("text").and_then(Value::as_str).or_else(|| c.as_str())
                            })
                            .filter(|s| !s.is_empty())
                    {
                        let mut asks = state.pending_asks.lock().await;
                        for ask in asks.values_mut() {
                            ask.text.push_str(chunk);
                        }
                    }
                    if kind_tag == "tool_call_update" {
                        if call_id.is_some_and(|id| ignored_hooks.contains(id)) {
                            if matches!(
                                update.get("status").and_then(Value::as_str),
                                Some("completed" | "failed" | "cancelled" | "error")
                            ) && let Some(id) = call_id
                            {
                                ignored_hooks.remove(id);
                            }
                            continue;
                        }
                        if matches!(
                            update.get("status").and_then(Value::as_str),
                            Some("completed" | "failed" | "cancelled" | "error")
                        ) {
                            already_started =
                                call_id.map(|id| started_tools.remove(id)).unwrap_or(false);
                            if let Some(id) = call_id {
                                state.pending_asks.lock().await.remove(id);
                            }
                        }
                    }
                }
                for event in map_session_update_with_state(&params, already_started) {
                    let _ = state.events.send(event);
                }
            }
            RpcInbound::Request { id, method, params }
                if method == "session/request_permission" =>
            {
                handle_permission(&state, &rpc, id, &params).await;
            }
            RpcInbound::Request { id, method, .. } => {
                let _ = rpc
                    .reply_error(id, -32601, &format!("客户端未实现方法: {method}"))
                    .await;
            }
            RpcInbound::Barrier(ack) => {
                let _ = ack.send(());
            }
            RpcInbound::Closed { stderr } => {
                let is_current = {
                    let mut guard = state.conn.lock().await;
                    if guard
                        .as_ref()
                        .is_some_and(|cur| Arc::ptr_eq(&cur.rpc, &rpc))
                    {
                        *guard = None;
                        true
                    } else {
                        false
                    }
                };
                if !is_current {
                    break;
                }
                let stderr = redact_mcp_secrets(&stderr, &state.mcp_servers);
                if !stderr.is_empty() && !state.stopped.load(Ordering::SeqCst) {
                    warn!("ACP 常驻进程退出，stderr: {stderr}");
                }
                state.cancel_pending_approvals().await;
                let _ = state
                    .events
                    .send(DriverEvent::ProcessStateChanged { alive: false });
                break;
            }
            RpcInbound::Notification { .. } => {}
        }
    }
}

async fn handle_permission<A: AcpAdapter>(
    state: &AcpState<A>,
    rpc: &Arc<JsonRpcClient>,
    rpc_id: Value,
    params: &Value,
) {
    let parsed = parse_permission_request(params);
    if *state.permission.lock().await == PermissionMode::Auto && parsed.allow_option_id.is_some() {
        if parsed.allow_is_always {
            state.used_allow_always.store(true, Ordering::SeqCst);
        }
        let outcome = permission_outcome(
            ApprovalDecision::Allow,
            parsed.allow_option_id.as_deref(),
            parsed.deny_option_id.as_deref(),
        );
        let _ = rpc.reply_ok(rpc_id, outcome).await;
        return;
    }
    let approval_id = Uuid::new_v4().to_string();
    state.approvals.lock().await.insert(
        approval_id.clone(),
        PendingApproval {
            rpc: Arc::clone(rpc),
            rpc_id,
            allow_option_id: parsed.allow_option_id,
            deny_option_id: parsed.deny_option_id,
        },
    );
    let _ = state.events.send(DriverEvent::ApprovalRequested {
        approval_id,
        tool_name: parsed.tool_name,
        summary: parsed.summary,
        detail: parsed.detail,
    });
}

impl<A: AcpAdapter> AcpState<A> {
    /// 回合结束前检查是否存在未完结的 `ask_question` / `AskQuestion` 调用，将其转为可点击的异步提问卡片。
    pub(super) async fn flush_deferred_questions(&self) {
        let pending: Vec<PendingAcpAsk> = self
            .pending_asks
            .lock()
            .await
            .drain()
            .map(|(_, v)| v)
            .collect();
        for ask in pending {
            let parsed = ask
                .raw_questions
                .as_deref()
                .and_then(parse_structured_questions)
                .or_else(|| parse_numbered_question_text(&ask.text));
            if let Some(q) = parsed {
                let _ = self.events.send(DriverEvent::QuestionRequested {
                    question_id: Uuid::new_v4().to_string(),
                    prompt: q.prompt,
                    options: q.options,
                    items: q.items,
                    deferred: true,
                });
            }
        }
    }
}

fn is_ask_question_tool(update: &Value) -> bool {
    for key in ["title", "name", "kind"] {
        if let Some(val) = update.get(key).and_then(Value::as_str) {
            let lower = val.to_ascii_lowercase();
            if lower.contains("ask_question")
                || lower.contains("askquestion")
                || lower.contains("askuserquestion")
            {
                return true;
            }
        }
    }
    update
        .get("rawInput")
        .and_then(|r| r.get("questions"))
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty())
}
