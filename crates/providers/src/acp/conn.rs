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
    AcpModel, AcpSystemPromptMode, attach_session_system_prompt, cancelled_outcome,
    detect_system_prompt_mode, find_exact_available_model, map_mcp_servers, parse_available_models,
    parse_permission_request, permission_outcome,
};
use crate::acp::prompt::ActivePrompt;
use crate::process::{redact_mcp_secrets, utf8_path};
use crate::stdio::jsonrpc::{JsonRpcClient, RpcInbound};
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, ProviderError};

const INIT_TIMEOUT: Duration = Duration::from_secs(20);
const SESSION_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);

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
    parameterized: bool,
    applied_model: Mutex<Option<DesiredModel>>,
    /// 仅在服务端未开放原生 systemPrompt 且本次新建原生线程时有值，首轮成功后清空。
    pub pending_runtime_prompt: Mutex<Option<String>>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct DesiredModel {
    pub model: String,
    pub effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
    pub context_tier: Option<String>,
}

pub(super) struct AcpState<A: AcpAdapter> {
    pub adapter: Arc<A>,
    pub scope: mesh_execution::SessionScope,
    pub cwd: PathBuf,
    pub mcp_servers: Vec<ExternalMcpServer>,
    pub system_prompt: Option<String>,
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
    pub turn_active: AtomicBool,
    pub active_prompt: Mutex<Option<ActivePrompt>>,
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
        let saved_id = self.external_id.lock().await.clone();
        let cmd = self
            .scope
            .agent(&bin, &self.cwd, self.adapter.kind(), saved_id.as_deref());
        let (channel, raw_rx) = NdjsonChannel::session(cmd, &args, &self.cwd, &[])?;
        let (rpc, inbound_rx) = JsonRpcClient::new(channel, raw_rx);
        let rpc = Arc::new(rpc);

        let state_for_inbound = Arc::clone(self);
        let rpc_for_inbound = Arc::clone(&rpc);
        tokio::spawn(async move {
            pump_inbound(state_for_inbound, rpc_for_inbound, inbound_rx).await;
        });

        let supports_parameters = self.adapter.parameterized_picker();
        let capabilities = if supports_parameters {
            json!({"_meta":{"parameterizedModelPicker": true}})
        } else {
            json!({})
        };
        let init = match rpc
            .call(
                "initialize",
                json!({ "protocolVersion": 1, "clientCapabilities": capabilities }),
                Some(INIT_TIMEOUT),
            )
            .await
        {
            Ok(res) => res,
            Err(err) => {
                rpc.shutdown().await;
                return Err(err);
            }
        };
        let prompt_mode = detect_system_prompt_mode(&init);

        let mcp_json = map_mcp_servers(&self.mcp_servers);
        let opened = open_or_load_session(
            &rpc,
            saved_id,
            &cwd_text,
            &mcp_json,
            prompt_mode,
            self.system_prompt.as_deref(),
        )
        .await;
        let (session_id, session_res, reset_reason, is_new_session) = match opened {
            Ok(quad) => quad,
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
        let pending_runtime_prompt = (prompt_mode == AcpSystemPromptMode::PromptFallback
            && is_new_session)
            .then(|| self.system_prompt.clone())
            .flatten();
        let live = Arc::new(LiveConn {
            rpc: Arc::clone(&rpc),
            session_id: session_id.clone(),
            available_models,
            parameterized: supports_parameters && super::parameters::available(&session_res),
            applied_model: Mutex::new(None),
            pending_runtime_prompt: Mutex::new(pending_runtime_prompt),
        });
        if let Err(err) = self.sync_model(&live).await {
            rpc.shutdown().await;
            return Err(err);
        }
        // session/load 可回放历史。先消费完回放帧，再允许同一原生 ID 开始新一轮。
        rpc.flush_inbound().await?;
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
        let mut applied = live.applied_model.lock().await;
        let desired = self.desired_model.lock().await.clone();
        if applied.as_ref() == Some(&desired) {
            return Ok(());
        }
        let requested = &desired.model;
        let effort = &desired.effort;
        let fast = desired.fast;
        let thinking = desired.thinking;
        let context_tier = &desired.context_tier;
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
        // 切换可能只完成部分选项，失败时不能继续信任旧缓存。
        *applied = None;
        if live.parameterized {
            super::parameters::apply(live, &resolved, &desired).await?;
            *applied = Some(desired);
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
            let fallback = (!in_whitelist && !self.adapter.parameterized_picker())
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
        *applied = Some(desired);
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
    prompt_mode: AcpSystemPromptMode,
    system_prompt: Option<&str>,
) -> Result<(String, Value, Option<String>, bool), ProviderError> {
    let mut reset_reason = None;
    if let Some(existing_id) = saved_id {
        let mut params = json!({ "sessionId": existing_id, "cwd": cwd, "mcpServers": mcp_json });
        attach_session_system_prompt(&mut params, prompt_mode, system_prompt);
        match rpc
            .call("session/load", params, Some(SESSION_TIMEOUT))
            .await
        {
            Ok(res) => {
                if let Some(actual) = res.get("sessionId")
                    && actual.as_str() != Some(existing_id.as_str())
                {
                    return Err(ProviderError::Process(
                        "ACP 续聊返回了不同的会话编号，已拒绝继续".into(),
                    ));
                }
                return Ok((existing_id, res, None, false));
            }
            Err(err) => {
                warn!("ACP session/load 失败，回退新建会话: {err}");
                reset_reason = Some(format!("ACP 续聊失败已重建会话: {err}"));
            }
        }
    }
    let mut params = json!({ "cwd": cwd, "mcpServers": mcp_json });
    attach_session_system_prompt(&mut params, prompt_mode, system_prompt);
    let res = rpc
        .call("session/new", params, Some(SESSION_TIMEOUT))
        .await?;
    let sid = res
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ProviderError::Process("ACP session/new 未返回 sessionId".into()))?
        .to_string();
    Ok((sid, res, reset_reason, true))
}

async fn pump_inbound<A: AcpAdapter>(
    state: Arc<AcpState<A>>,
    rpc: Arc<JsonRpcClient>,
    mut rx: mpsc::Receiver<RpcInbound>,
) {
    while let Some(msg) = rx.recv().await {
        match msg {
            RpcInbound::Notification { method, params } if method == "session/update" => {
                if !state.cancelled.load(Ordering::SeqCst)
                    && let Some(prompt) = state.active_prompt.lock().await.as_mut()
                    && prompt.owns(&rpc, &params)
                {
                    prompt.update(state.adapter.as_ref(), &params).await;
                }
            }
            RpcInbound::Request { id, method, params }
                if method == "session/request_permission" =>
            {
                let cancelled = state.cancelled.load(Ordering::SeqCst);
                let owned = {
                    let mut guard = state.active_prompt.lock().await;
                    match guard.as_mut() {
                        Some(p) if p.owns(&rpc, &params) => {
                            if !cancelled {
                                // 本会话继续发起工具权限审批，说明此前暂存的候选错误文本并非断流尾帧。
                                p.flush_error_frame();
                            }
                            true
                        }
                        _ => false,
                    }
                };
                if owned && !cancelled {
                    handle_permission(&state, &rpc, id, &params).await;
                } else {
                    let _ = rpc.reply_ok(id, cancelled_outcome()).await;
                }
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
    if state.cancelled.load(Ordering::SeqCst) {
        let _ = rpc.reply_ok(rpc_id, cancelled_outcome()).await;
        return;
    }
    let parsed = parse_permission_request(params);
    if *state.permission.lock().await == PermissionMode::Auto && parsed.allow_option_id.is_some() {
        if state.cancelled.load(Ordering::SeqCst) {
            let _ = rpc.reply_ok(rpc_id, cancelled_outcome()).await;
            return;
        }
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
    {
        let mut approvals = state.approvals.lock().await;
        if state.cancelled.load(Ordering::SeqCst) {
            drop(approvals);
            let _ = rpc.reply_ok(rpc_id, cancelled_outcome()).await;
            return;
        }
        approvals.insert(
            approval_id.clone(),
            PendingApproval {
                rpc: Arc::clone(rpc),
                rpc_id,
                allow_option_id: parsed.allow_option_id,
                deny_option_id: parsed.deny_option_id,
            },
        );
    }
    let _ = state.events.send(DriverEvent::ApprovalRequested {
        approval_id,
        tool_name: parsed.tool_name,
        summary: parsed.summary,
        detail: parsed.detail,
    });
}
