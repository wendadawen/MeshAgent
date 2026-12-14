//! ACP 常驻连接管理：握手初始化、会话加载/新建、模型同步与入站事件/审批分派。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mesh_protocol::{ApprovalDecision, ErrorPayload, ExternalMcpServer, PermissionMode, TurnUsage};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::warn;

use crate::acp::AcpAdapter;
use crate::acp::map::{
    AcpSystemPromptMode, attach_session_system_prompt, cancelled_outcome,
    detect_system_prompt_mode, map_mcp_servers, parse_permission_request, permission_outcome,
};
use crate::acp::models::{AcpModel, default_resolve_model, parse_available_models};
use crate::acp::prompt::ActivePrompt;
use crate::process::utf8_path;
use crate::session_kit::{
    ConnClosed, ConnSlot, LiveProcess, PendingMap, TurnFlags, emit_turn_finished, on_conn_closed,
    publish_external_id,
};
use crate::stdio::jsonrpc::{JsonRpcClient, RpcFailure, RpcInbound};
use crate::traits::{DriverEvent, ProviderError};

const INIT_TIMEOUT: Duration = Duration::from_secs(20);
const SESSION_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) struct PendingApproval {
    pub rpc: Arc<JsonRpcClient>,
    pub rpc_id: Value,
    pub allow_option_id: Option<String>,
    pub allow_is_always: bool,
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
    /// 记录本连接是否曾向 ACP 回复过 `allow_always`；在 `Ask` 模式下需重启该连接清除永久放行缓存。
    pub used_allow_always: AtomicBool,
}

impl LiveProcess for LiveConn {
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

#[cfg(test)]
impl LiveConn {
    pub(super) fn for_test(rpc: Arc<JsonRpcClient>, session_id: String) -> Self {
        Self {
            rpc,
            session_id,
            available_models: Vec::new(),
            parameterized: false,
            applied_model: Mutex::new(None),
            pending_runtime_prompt: Mutex::new(None),
            used_allow_always: AtomicBool::new(false),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DesiredModel {
    pub model: String,
    pub effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
    pub context_tier: Option<String>,
}

pub(super) struct AcpState {
    pub adapter: Arc<dyn AcpAdapter>,
    pub cached_models: Arc<Mutex<Vec<AcpModel>>>,
    pub cwd: PathBuf,
    pub mcp_servers: Vec<ExternalMcpServer>,
    pub system_prompt: Option<String>,
    pub events: mpsc::UnboundedSender<DriverEvent>,
    pub external_id: Mutex<Option<String>>,
    pub desired_model: Mutex<DesiredModel>,
    /// 跨重连缓存上次从 `session/new` 获取的模型目录，供 `session/load` 未返回 `availableModels` 时兜底。
    pub known_models: Mutex<Vec<AcpModel>>,
    pub permission: Mutex<PermissionMode>,
    pub conn: ConnSlot<LiveConn>,
    /// 串行化初始化握手，绝不持 `conn` 锁跨越启动，确保 `stop()`/`interrupt()`/`process_status()` 即时响应。
    pub ready_gate: Mutex<()>,
    pub approvals: PendingMap<PendingApproval>,
    pub flags: TurnFlags,
    pub active_prompt: Mutex<Option<ActivePrompt>>,
}

impl AcpState {
    /// 若当前处于 `Ask` 模式且存活连接曾放行过 `allow_always`，立即关闭该连接清除永久放行缓存。
    /// 调用方须自行确保当前时机允许关闭连接（如 `set_permission` 在空闲态调用，或 `run_turn` 轮末 / `execute_turn` 轮首调用）。
    pub(super) async fn reset_allow_always_conn(&self) {
        if *self.permission.lock().await == PermissionMode::Ask
            && let Some(live) = self.conn.get().await
            && live.used_allow_always.swap(false, Ordering::SeqCst)
        {
            let _ = self.conn.clear_if(|cur| Arc::ptr_eq(cur, &live)).await;
            live.shutdown().await;
        }
    }

    /// 认领本轮收尾权并推送归一化的 `TurnFinished`；旧轮与重复收尾静默忽略。
    pub(super) fn finish_turn(
        &self,
        turn_gen: u64,
        ok: bool,
        interrupted: bool,
        error: Option<ErrorPayload>,
        usage: Option<TurnUsage>,
    ) {
        if let Some(cancelled) = self.flags.finish_turn(turn_gen) {
            emit_turn_finished(&self.events, cancelled, ok, interrupted, error, usage);
        }
    }

    /// 确保常驻 ACP 子进程存活且会话已就绪；若意外退出则自动拉起并 `session/load` 恢复。
    pub(super) async fn ensure_ready(self: &Arc<Self>) -> Result<Arc<LiveConn>, ProviderError> {
        let _ready = self.ready_gate.lock().await;
        self.flags.ensure_running()?;
        if let Some(existing) = self.conn.get_alive().await {
            return Ok(existing);
        }

        let (bin, args) = self.adapter.launch_command()?;
        let cwd_text = utf8_path(&self.cwd)?;
        let saved_id = self.external_id.lock().await.clone();
        let supports_parameters = self.adapter.parameterized_picker();
        let capabilities = if supports_parameters {
            json!({"_meta":{"parameterizedModelPicker": true}})
        } else {
            json!({})
        };
        let (rpc, init, guard) = JsonRpcClient::launch_with_init(
            &bin,
            &args,
            &self.cwd,
            &[],
            json!({ "protocolVersion": 1, "clientCapabilities": capabilities }),
            INIT_TIMEOUT,
            |rpc, inbound_rx| {
                tokio::spawn(pump_inbound(Arc::clone(self), rpc, inbound_rx));
            },
        )
        .await?;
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
                guard.disarm();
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
                self.cached_models.lock().await.clone()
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
            used_allow_always: AtomicBool::new(false),
        });
        if let Err(err) = self.sync_model(&live).await {
            rpc.shutdown().await;
            guard.disarm();
            return Err(err);
        }
        // session/load 可回放历史。先消费完回放帧，再允许同一原生 ID 开始新一轮。
        rpc.flush_inbound().await?;
        self.conn.install(Arc::clone(&live), &self.flags).await?;
        guard.disarm();

        if let Some(reason) = reset_reason {
            let _ = self.events.send(DriverEvent::SessionReset { reason });
        }
        publish_external_id(&self.external_id, &self.events, session_id).await;
        let _ = self
            .events
            .send(DriverEvent::ProcessStateChanged { alive: true });
        Ok(live)
    }

    pub(super) async fn sync_model(&self, live: &LiveConn) -> Result<(), ProviderError> {
        let desired = self.desired_model.lock().await;
        self.sync_model_to(live, &desired).await
    }

    pub(super) async fn sync_model_to(
        &self,
        live: &LiveConn,
        desired: &DesiredModel,
    ) -> Result<(), ProviderError> {
        let mut applied = live.applied_model.lock().await;
        if applied.as_ref() == Some(desired) {
            return Ok(());
        }
        let req_trimmed = desired.model.trim();
        if req_trimmed.is_empty() || req_trimmed == "default" {
            return Ok(());
        }
        let resolved = default_resolve_model(
            req_trimmed,
            desired.effort.as_deref(),
            desired.fast,
            desired.thinking,
            desired.context_tier.as_deref(),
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
            super::parameters::apply(live, &resolved, desired).await?;
        } else {
            live.rpc
                .call(
                    "session/set_model",
                    json!({ "sessionId": live.session_id, "modelId": resolved }),
                    Some(CONTROL_TIMEOUT),
                )
                .await
                .map_err(|err| {
                    ProviderError::Process(format!("ACP 切换模型 `{resolved}` 失败: {err}"))
                })?;
        }
        *applied = Some(desired.clone());
        Ok(())
    }

    pub(super) async fn cancel_pending_approvals(&self) {
        for item in self.approvals.drain().await {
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
            .call_detailed("session/load", params, Some(SESSION_TIMEOUT))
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
            Err(RpcFailure::Remote(err)) if !rpc.is_closed() => {
                warn!("ACP session/load 失败，回退新建会话: {err}");
                reset_reason = Some(format!("ACP 续聊失败已重建会话: {err}"));
            }
            Err(err) => return Err(err.into()),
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

pub(super) async fn pump_inbound(
    state: Arc<AcpState>,
    rpc: Arc<JsonRpcClient>,
    mut rx: mpsc::Receiver<RpcInbound>,
) {
    while let Some(msg) = rx.recv().await {
        match msg {
            RpcInbound::Notification { method, params } if method == "session/update" => {
                if !state.flags.is_cancelled()
                    && let Some(prompt) = state.active_prompt.lock().await.as_mut()
                    && prompt.owns(&rpc, &params)
                {
                    prompt.update(state.adapter.as_ref(), &params).await;
                }
            }
            RpcInbound::Request { id, method, params }
                if method == "session/request_permission" =>
            {
                let cancelled = state.flags.is_cancelled();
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
                let closed = ConnClosed {
                    driver: "ACP",
                    stderr: &stderr,
                    mcp_servers: &state.mcp_servers,
                    flags: &state.flags,
                    events: &state.events,
                };
                // ACP 回合由 `run_turn` 独占收尾（保留断流错误帧并区分 `AgentConnection`），
                // 此处绝不代结 `turn_gen`，避免旧连接延迟关闭误杀下一轮 `ensure_ready` 中的新回合。
                let owned = on_conn_closed(
                    &state.conn,
                    |cur| Arc::ptr_eq(&cur.rpc, &rpc),
                    closed,
                    |_, _, _| std::future::ready(()),
                )
                .await;
                if owned {
                    state.cancel_pending_approvals().await;
                }
                break;
            }
            RpcInbound::Notification { .. } => {}
        }
    }
}

async fn handle_permission(
    state: &AcpState,
    rpc: &Arc<JsonRpcClient>,
    rpc_id: Value,
    params: &Value,
) {
    if state.flags.is_cancelled() {
        let _ = rpc.reply_ok(rpc_id, cancelled_outcome()).await;
        return;
    }
    let parsed = parse_permission_request(params);
    if *state.permission.lock().await == PermissionMode::Auto && parsed.allow_option_id.is_some() {
        if state.flags.is_cancelled() {
            let _ = rpc.reply_ok(rpc_id, cancelled_outcome()).await;
            return;
        }
        let outcome = permission_outcome(
            ApprovalDecision::Allow,
            parsed.allow_option_id.as_deref(),
            parsed.deny_option_id.as_deref(),
        );
        if rpc.reply_ok(rpc_id, outcome).await.is_ok()
            && parsed.allow_is_always
            && let Some(live) = state.conn.get().await
            && Arc::ptr_eq(&live.rpc, rpc)
        {
            live.used_allow_always.store(true, Ordering::SeqCst);
        }
        return;
    }
    let pending = PendingApproval {
        rpc: Arc::clone(rpc),
        rpc_id: rpc_id.clone(),
        allow_option_id: parsed.allow_option_id,
        allow_is_always: parsed.allow_is_always,
        deny_option_id: parsed.deny_option_id,
    };
    let Some(approval_id) = state
        .approvals
        .insert_if(|| !state.flags.is_cancelled(), pending)
        .await
    else {
        let _ = rpc.reply_ok(rpc_id, cancelled_outcome()).await;
        return;
    };
    let _ = state.events.send(DriverEvent::ApprovalRequested {
        approval_id,
        tool_name: parsed.tool_name,
        summary: parsed.summary,
        detail: parsed.detail,
    });
}
