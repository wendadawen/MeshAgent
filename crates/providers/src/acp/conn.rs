//! ACP 常驻连接管理：握手初始化、会话加载/新建、模型同步与入站事件/审批分派。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mesh_protocol::{ErrorPayload, ExternalMcpServer, PermissionMode, TurnUsage};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};
use tracing::warn;

use crate::acp::AcpAdapter;
use crate::acp::map::{
    AcpSystemPromptMode, attach_session_system_prompt, cancelled_outcome, client_capabilities,
    detect_resume_capability, detect_system_prompt_mode, map_mcp_servers, merge_session_meta,
};
use crate::acp::models::{
    AcpModel, parse_legacy_default_model, parse_legacy_models, resolve_model,
};
use crate::acp::prompt::ActivePrompt;
use crate::acp::question_flow::PendingQuestion;
use crate::process::{redact_mcp_secrets, utf8_path};
use crate::redact::build_mcp_redactor;
use crate::session_kit::{
    ConnSlot, LiveProcess, PendingMap, TurnFlags, emit_turn_finished, publish_external_id,
};
use crate::stdio::jsonrpc::{JsonRpcClient, JsonRpcLaunch, RpcFailure, RpcResponseWaiter};
use crate::traits::{DriverEvent, ProviderError};

pub(super) use crate::acp::inbound::pump_inbound;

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

pub(super) struct SteerHandle {
    pub turn_gen: u64,
    pub rpc: Arc<JsonRpcClient>,
    pub session_id: String,
    pub tx: mpsc::UnboundedSender<oneshot::Receiver<Option<RpcResponseWaiter>>>,
}

pub(super) enum SyncOutcome {
    Applied,
    NeedsReconnect,
}

pub(super) struct LiveConn {
    pub rpc: Arc<JsonRpcClient>,
    pub session_id: String,
    available_models: Vec<AcpModel>,
    default_model: Option<DesiredModel>,
    model_config_id: Option<String>,
    pub native_steer: bool,
    applied_model: Mutex<Option<DesiredModel>>,
    /// 记录本连接是否曾向 ACP 回复过 `allow_always`；在 `Ask` 模式下需重启该连接清除永久放行缓存。
    pub used_allow_always: AtomicBool,
}

impl LiveConn {
    /// 按 `session/new` / `session/resume` / `session/load` 回包构建连接模型视图：
    /// 若服务端提供标准 `configOptions` 模型项，则严格以 `configOptions` 为唯一模型与默认档位真源；
    /// 否则回落到传统 `models.availableModels` 与冷恢复缓存。
    pub(super) fn from_session_response(
        rpc: Arc<JsonRpcClient>,
        session_id: String,
        session_res: &Value,
        fallback_legacy_models: Vec<AcpModel>,
        native_steer: bool,
    ) -> Self {
        let (model_config_id, available_models, default_model) = if let Some(cfg) =
            super::parameters::inspect(session_res)
        {
            (Some(cfg.model_config_id), cfg.models, cfg.default_model)
        } else {
            let legacy = parse_legacy_models(session_res);
            let available_models = if !legacy.is_empty() {
                legacy
            } else {
                fallback_legacy_models
            };
            let default_model = parse_legacy_default_model(session_res).map(|model| DesiredModel {
                model,
                effort: None,
            });
            (None, available_models, default_model)
        };
        Self {
            rpc,
            session_id,
            available_models,
            default_model,
            model_config_id,
            native_steer,
            applied_model: Mutex::new(None),
            used_allow_always: AtomicBool::new(false),
        }
    }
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
            default_model: None,
            model_config_id: None,
            native_steer: false,
            applied_model: Mutex::new(None),
            used_allow_always: AtomicBool::new(false),
        }
    }

    pub(super) fn with_default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = Some(DesiredModel {
            model: model.into(),
            effort: None,
        });
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DesiredModel {
    pub model: String,
    pub effort: Option<String>,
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
    pub questions: PendingMap<PendingQuestion>,
    pub flags: TurnFlags,
    pub active_prompt: Mutex<Option<ActivePrompt>>,
    pub active_steer: Mutex<Option<SteerHandle>>,
}

impl AcpState {
    /// 若当前处于 `Ask` 模式且存活连接曾放行过 `allow_always`，在 `ready_gate` 下关闭该连接清除永久放行缓存。
    pub(super) async fn reset_allow_always_conn(&self) {
        let _ready = self.ready_gate.lock().await;
        if *self.permission.lock().await == PermissionMode::Ask
            && let Some(live) = self.conn.get().await
            && live.used_allow_always.swap(false, Ordering::SeqCst)
        {
            self.conn
                .detach_if_and_shutdown(|cur| Arc::ptr_eq(cur, &live), &self.events, &self.flags)
                .await;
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
        let (rpc, init, guard) = JsonRpcClient::launch_with_init(
            JsonRpcLaunch {
                bin: &bin,
                args: &args,
                cwd: &self.cwd,
                env: &[],
                init_params: json!({
                    "protocolVersion": 1,
                    "clientCapabilities": client_capabilities()
                }),
                timeout: INIT_TIMEOUT,
                redactor: Some(build_mcp_redactor(&self.mcp_servers)),
            },
            |rpc, inbound_rx| {
                tokio::spawn(pump_inbound(Arc::clone(self), rpc, inbound_rx));
            },
        )
        .await?;
        let prompt_mode = detect_system_prompt_mode(&init);
        let can_resume = detect_resume_capability(&init);
        let extra_meta = self.adapter.session_meta(&init, &self.mcp_servers);
        let native_steer = self.adapter.supports_native_steer(&init);

        let mcp_json = map_mcp_servers(&self.mcp_servers);
        let opened = open_or_load_session(
            &rpc,
            OpenSessionReq {
                saved_id,
                cwd: &cwd_text,
                mcp_json: &mcp_json,
                mcp_servers: &self.mcp_servers,
                prompt_mode,
                system_prompt: self.system_prompt.as_deref(),
                can_resume,
                extra_meta: extra_meta.as_ref(),
            },
        )
        .await;
        let (session_id, session_res, reset_reason) = match opened {
            Ok(triple) => triple,
            Err(err) => {
                rpc.shutdown().await;
                guard.disarm();
                return Err(err);
            }
        };

        let legacy_models = parse_legacy_models(&session_res);
        let fallback_legacy = if !legacy_models.is_empty() {
            *self.known_models.lock().await = legacy_models.clone();
            legacy_models
        } else {
            let known = self.known_models.lock().await.clone();
            if !known.is_empty() {
                known
            } else {
                self.cached_models.lock().await.clone()
            }
        };
        let live = Arc::new(LiveConn::from_session_response(
            Arc::clone(&rpc),
            session_id.clone(),
            &session_res,
            fallback_legacy,
            native_steer,
        ));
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
            let reason = redact_mcp_secrets(&reason, &self.mcp_servers);
            let _ = self.events.send(DriverEvent::SessionReset { reason });
        }
        publish_external_id(&self.external_id, &self.events, session_id).await;
        let _ = self
            .events
            .send(DriverEvent::ProcessStateChanged { alive: true });
        Ok(live)
    }

    pub(super) async fn sync_model(&self, live: &LiveConn) -> Result<SyncOutcome, ProviderError> {
        let desired = self.desired_model.lock().await.clone();
        self.sync_model_to(live, &desired).await
    }

    async fn apply_remote_model(
        &self,
        live: &LiveConn,
        resolved: &str,
        effort: Option<&str>,
    ) -> Result<(), ProviderError> {
        if let Some(config_id) = live.model_config_id.as_deref() {
            super::parameters::apply(live, config_id, resolved, effort).await
        } else {
            live.rpc
                .call(
                    "session/set_model",
                    json!({ "sessionId": live.session_id, "modelId": resolved }),
                    Some(CONTROL_TIMEOUT),
                )
                .await
                .map(|_| ())
                .map_err(|err| {
                    ProviderError::Process(redact_mcp_secrets(
                        &format!("ACP 切换模型 `{resolved}` 失败: {err}"),
                        &self.mcp_servers,
                    ))
                })
        }
    }

    pub(super) async fn sync_model_to(
        &self,
        live: &LiveConn,
        desired: &DesiredModel,
    ) -> Result<SyncOutcome, ProviderError> {
        let mut applied = live.applied_model.lock().await;
        if applied.as_ref() == Some(desired) {
            return Ok(SyncOutcome::Applied);
        }
        let req_trimmed = desired.model.trim();
        if req_trimmed.is_empty() || req_trimmed == "default" {
            let had_explicit = applied.take().is_some();
            if !had_explicit && desired.effort.is_none() {
                return Ok(SyncOutcome::Applied);
            }
            if let Some(default_model) = live.default_model.as_ref() {
                let effort = desired
                    .effort
                    .as_deref()
                    .or(default_model.effort.as_deref());
                self.apply_remote_model(live, &default_model.model, effort)
                    .await?;
                if desired.effort.is_some() {
                    *applied = Some(desired.clone());
                }
                return Ok(SyncOutcome::Applied);
            }
            return if had_explicit {
                Ok(SyncOutcome::NeedsReconnect)
            } else {
                Ok(SyncOutcome::Applied)
            };
        }
        let parameterized = live.model_config_id.is_some();
        let resolved = resolve_model(
            req_trimmed,
            desired.effort.as_deref(),
            &live.available_models,
            parameterized,
        )
        .or_else(|| {
            live.available_models
                .is_empty()
                .then(|| (req_trimmed.to_owned(), desired.effort.clone()))
        });
        let Some((resolved, effective_effort)) = resolved else {
            return Err(ProviderError::InvalidInput(format!(
                "ACP 服务端未提供匹配的模型变体: {req_trimmed}"
            )));
        };
        // 切换可能只完成部分选项，失败时不能继续信任旧缓存。
        *applied = None;
        self.apply_remote_model(live, &resolved, effective_effort.as_deref())
            .await?;
        *applied = Some(desired.clone());
        Ok(SyncOutcome::Applied)
    }

    pub(super) async fn cancel_pending_approvals(&self, rpc: Option<&Arc<JsonRpcClient>>) {
        for item in self
            .approvals
            .drain_matching(rpc, |item, target| Arc::ptr_eq(&item.rpc, target))
            .await
        {
            let _ = item.rpc.reply_ok(item.rpc_id, cancelled_outcome()).await;
        }
    }
}

fn attach_session_context(
    params: &mut Value,
    prompt_mode: Option<AcpSystemPromptMode>,
    system_prompt: Option<&str>,
    extra_meta: Option<&Value>,
) {
    attach_session_system_prompt(params, prompt_mode, system_prompt);
    if let Some(meta) = extra_meta {
        merge_session_meta(params, meta);
    }
}

pub(super) struct OpenSessionReq<'a> {
    pub saved_id: Option<String>,
    pub cwd: &'a str,
    pub mcp_json: &'a Value,
    pub mcp_servers: &'a [ExternalMcpServer],
    pub prompt_mode: Option<AcpSystemPromptMode>,
    pub system_prompt: Option<&'a str>,
    pub can_resume: bool,
    pub extra_meta: Option<&'a Value>,
}

async fn try_existing_session(
    rpc: &JsonRpcClient,
    method: &str,
    existing_id: &str,
    req: &OpenSessionReq<'_>,
) -> Result<Result<Value, String>, ProviderError> {
    let mut params = json!({
        "sessionId": existing_id,
        "cwd": req.cwd,
        "mcpServers": req.mcp_json,
    });
    attach_session_context(
        &mut params,
        req.prompt_mode,
        req.system_prompt,
        req.extra_meta,
    );
    match rpc
        .call_detailed(method, params, Some(SESSION_TIMEOUT))
        .await
    {
        Ok(res) => {
            if let Some(actual) = res.get("sessionId")
                && actual.as_str() != Some(existing_id)
            {
                return Err(ProviderError::Process(
                    "ACP 续聊返回了不同的会话编号，已拒绝继续".into(),
                ));
            }
            Ok(Ok(res))
        }
        Err(RpcFailure::Remote(err)) if !rpc.is_closed() => {
            Ok(Err(redact_mcp_secrets(&err.to_string(), req.mcp_servers)))
        }
        Err(err) => Err(err.into()),
    }
}

pub(super) async fn open_or_load_session(
    rpc: &JsonRpcClient,
    req: OpenSessionReq<'_>,
) -> Result<(String, Value, Option<String>), ProviderError> {
    let mut reset_reason = None;
    if let Some(existing_id) = req.saved_id.as_deref() {
        if req.can_resume {
            match try_existing_session(rpc, "session/resume", existing_id, &req).await? {
                Ok(res) => return Ok((existing_id.to_owned(), res, None)),
                Err(redacted) => {
                    warn!("ACP session/resume 失败，降级尝试 session/load: {redacted}");
                }
            }
        }
        match try_existing_session(rpc, "session/load", existing_id, &req).await? {
            Ok(res) => return Ok((existing_id.to_owned(), res, None)),
            Err(redacted) => {
                warn!("ACP session/load 失败，回退新建会话: {redacted}");
                reset_reason = Some(format!("ACP 续聊失败已重建会话: {redacted}"));
            }
        }
    }
    let mut params = json!({ "cwd": req.cwd, "mcpServers": req.mcp_json });
    attach_session_context(
        &mut params,
        req.prompt_mode,
        req.system_prompt,
        req.extra_meta,
    );
    let res = rpc
        .call("session/new", params, Some(SESSION_TIMEOUT))
        .await?;
    let sid = res
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ProviderError::Process("ACP session/new 未返回 sessionId".into()))?
        .to_string();
    Ok((sid, res, reset_reason))
}

#[cfg(test)]
pub(super) struct StubAdapter;

#[cfg(test)]
#[async_trait::async_trait]
impl AcpAdapter for StubAdapter {
    fn kind(&self) -> mesh_protocol::ProviderKind {
        mesh_protocol::ProviderKind::Agy
    }

    async fn probe(&self) -> (mesh_protocol::ProviderInfo, Vec<AcpModel>) {
        (
            crate::session_kit::unavailable_provider_info(
                mesh_protocol::ProviderKind::Agy,
                "Stub",
                "ACP",
            ),
            Vec::new(),
        )
    }

    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError> {
        Err(ProviderError::Unavailable("test stub".into()))
    }
}

#[cfg(test)]
impl AcpState {
    pub(super) fn for_test(
        adapter: Arc<dyn AcpAdapter>,
        permission: PermissionMode,
        external_id: Option<&str>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<DriverEvent>) {
        let (events, rx) = mpsc::unbounded_channel();
        let state = Arc::new(Self {
            adapter,
            cached_models: Arc::new(Mutex::new(Vec::new())),
            cwd: std::env::temp_dir(),
            mcp_servers: Vec::new(),
            system_prompt: None,
            events,
            external_id: Mutex::new(external_id.map(str::to_owned)),
            desired_model: Mutex::new(DesiredModel {
                model: "default".into(),
                effort: None,
            }),
            known_models: Mutex::new(Vec::new()),
            permission: Mutex::new(permission),
            conn: ConnSlot::default(),
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            questions: PendingMap::default(),
            flags: TurnFlags::default(),
            active_prompt: Mutex::new(None),
            active_steer: Mutex::new(None),
        });
        (state, rx)
    }
}
