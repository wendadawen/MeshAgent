//! ACP 常驻连接管理：握手初始化、会话加载/新建、模型同步与入站事件/审批分派。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use mesh_protocol::{ErrorPayload, ExternalMcpServer, PermissionMode, TurnUsage};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot, watch};

use crate::acp::AcpAdapter;
use crate::acp::map::{
    client_capabilities, detect_resume_capability, detect_system_prompt_mode, map_mcp_servers,
};
use crate::acp::models::{
    AcpModel, parse_legacy_default_model, parse_legacy_models, resolve_model,
};
#[cfg(test)]
pub(super) use crate::acp::open_session::StubAdapter;
pub(super) use crate::acp::open_session::{
    OpenSessionReq, legacy_fallback_model, open_or_load_session,
};
use crate::acp::permission::cancelled_outcome;
use crate::acp::prompt::ActivePrompt;
use crate::acp::question_flow::PendingQuestion;
use crate::process::utf8_path;
use crate::redact::{build_mcp_redactor, redact_mcp_secrets};
use crate::session_kit::{
    ConnSlot, LiveProcess, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags, emit_turn_finished,
    publish_external_id,
};
use crate::stdio::jsonrpc::{JsonRpcClient, JsonRpcLaunch, RpcResponseWaiter};
use crate::traits::{DriverEvent, ProviderError};

pub(super) use crate::acp::inbound::pump_inbound;

const INIT_TIMEOUT: Duration = Duration::from_secs(20);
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

/// 远端常驻连接当前已确认应用的模型三态：区分初始默认、显式已应用与同步中途未明态。
#[derive(Debug, Clone, PartialEq, Eq)]
enum AppliedModel {
    ServerDefault,
    Explicit(DesiredModel),
    Unknown,
}

pub(super) struct LiveConn {
    pub rpc: Arc<JsonRpcClient>,
    pub session_id: String,
    available_models: Vec<AcpModel>,
    pub(super) default_model: Option<DesiredModel>,
    model_config_id: Option<String>,
    pub native_steer: bool,
    applied_model: Mutex<AppliedModel>,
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
            applied_model: Mutex::new(AppliedModel::ServerDefault),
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
        Self::from_session_response(rpc, session_id, &Value::Null, Vec::new(), false)
    }

    pub(super) fn with_default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = Some(DesiredModel {
            model: model.into(),
            effort: None,
        });
        self
    }

    pub(super) fn with_parameterized_default(
        mut self,
        config_id: impl Into<String>,
        model: impl Into<String>,
        effort: Option<&str>,
    ) -> Self {
        self.model_config_id = Some(config_id.into());
        self.default_model = Some(DesiredModel {
            model: model.into(),
            effort: effort.map(str::to_owned),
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
    /// 单调递增模型切换序号与已落盘序号，防旧并发 `set_model` 覆写新目标。
    pub model_seq: AtomicU64,
    pub desired_model_seq: AtomicU64,
    /// 跨重连缓存上次从 `session/new` 获取的模型目录，供 `session/load` 未返回 `availableModels` 时兜底。
    pub known_models: Mutex<Vec<AcpModel>>,
    /// 冷启动传统模式缺失模型目录时仅同步探测一次 `adapter.probe()`，避免重复拉起短命探测。
    pub probed_legacy_catalog: AtomicBool,
    pub permission: Mutex<PermissionMode>,
    pub conn: ConnSlot<LiveConn>,
    /// 串行化初始化握手，绝不持 `conn` 锁跨越启动，确保 `stop()`/`interrupt()`/`process_status()` 即时响应。
    pub ready_gate: Mutex<()>,
    pub approvals: PendingMap<PendingApproval>,
    pub questions: PendingMap<PendingQuestion>,
    pub flags: TurnFlags,
    /// 会话停机通知通道，确保握手与入站泵在 `stop()` 或 `Drop` 时立即可中止并打破强引用环。
    pub stopped_tx: watch::Sender<bool>,
    /// 当前存活的 `AcpSession` 句柄计数（仅最后一个持有者 `Drop` 时触发停机回收）。
    pub session_owners: AtomicUsize,
    pub active_prompt: Mutex<Option<ActivePrompt>>,
    pub active_steer: Mutex<Option<SteerHandle>>,
}

impl AcpState {
    /// 按单调序号提交目标模型，仅在 `seq` 晚于已提交序号时更新，杜绝旧切换覆写新目标。
    pub(super) async fn commit_desired_model(&self, seq: u64, next: DesiredModel) {
        let mut desired = self.desired_model.lock().await;
        if seq > self.desired_model_seq.load(Ordering::SeqCst) {
            *desired = next;
            self.desired_model_seq.store(seq, Ordering::SeqCst);
        }
    }

    /// 若当前处于 `Ask` 模式且存活连接曾放行过 `allow_always`，在 `ready_gate` 下关闭该连接清除永久放行缓存。
    pub(super) async fn reset_allow_always_conn(&self) {
        if *self.permission.lock().await != PermissionMode::Ask
            || !self
                .conn
                .get()
                .await
                .is_some_and(|live| live.used_allow_always.load(Ordering::SeqCst))
        {
            return;
        }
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
        let mut stopped_rx = self.stopped_tx.subscribe();
        let launch_fut = JsonRpcClient::launch_with_init(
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
            |rpc, inbound_rx| self.spawn_guarded_pump(rpc, inbound_rx),
        );
        let (rpc, init, guard) = or_stopped(&self.flags, &mut stopped_rx, launch_fut).await?;
        let extra_meta = self.adapter.session_meta(&init, &self.mcp_servers);
        let mcp_json = map_mcp_servers(&self.mcp_servers);
        let open_fut = open_or_load_session(
            &rpc,
            OpenSessionReq {
                saved_id,
                cwd: &cwd_text,
                mcp_json: &mcp_json,
                mcp_servers: &self.mcp_servers,
                prompt_mode: detect_system_prompt_mode(&init),
                system_prompt: self.system_prompt.as_deref(),
                can_resume: detect_resume_capability(&init),
                extra_meta: extra_meta.as_ref(),
            },
        );
        let (session_id, session_res, reset_reason) =
            match or_stopped(&self.flags, &mut stopped_rx, open_fut).await {
                Ok(triple) => triple,
                Err(err) => {
                    rpc.shutdown().await;
                    guard.disarm();
                    return Err(err);
                }
            };

        let fallback_legacy = if super::parameters::inspect(&session_res).is_some() {
            Vec::new()
        } else {
            let legacy_models = parse_legacy_models(&session_res);
            if !legacy_models.is_empty() {
                *self.known_models.lock().await = legacy_models.clone();
                self.probed_legacy_catalog.store(true, Ordering::SeqCst);
                legacy_models
            } else {
                self.resolve_legacy_catalog().await
            }
        };
        let live = Arc::new(LiveConn::from_session_response(
            Arc::clone(&rpc),
            session_id.clone(),
            &session_res,
            fallback_legacy,
            self.adapter.supports_native_steer(&init),
        ));
        if let Err(err) = or_stopped(&self.flags, &mut stopped_rx, self.sync_model(&live)).await {
            rpc.shutdown().await;
            guard.disarm();
            return Err(err);
        }
        // session/load 可回放历史。先消费完回放帧，再允许同一原生 ID 开始新一轮。
        rpc.flush_inbound().await?;
        self.conn
            .install_and_notify(Arc::clone(&live), &self.flags, &self.events)
            .await?;
        guard.disarm();

        if let Some(reason) = reset_reason {
            let reason = redact_mcp_secrets(&reason, &self.mcp_servers);
            let _ = self.events.send(DriverEvent::SessionReset { reason });
        }
        publish_external_id(&self.external_id, &self.events, session_id).await;
        Ok(live)
    }

    async fn resolve_legacy_catalog(&self) -> Vec<AcpModel> {
        let known = self.known_models.lock().await.clone();
        if !known.is_empty() {
            return known;
        }
        let cached = self.cached_models.lock().await.clone();
        if !cached.is_empty() {
            return cached;
        }
        if self.probed_legacy_catalog.swap(true, Ordering::SeqCst) {
            return Vec::new();
        }
        let (_, probed) = self.adapter.probe().await;
        if !probed.is_empty() {
            *self.known_models.lock().await = probed.clone();
            let mut cache = self.cached_models.lock().await;
            if cache.is_empty() {
                *cache = probed.clone();
            }
        }
        probed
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
        let req_trimmed = desired.model.trim();
        let is_default_req = req_trimmed.is_empty() || req_trimmed == "default";
        if is_default_req && desired.effort.is_none() {
            if matches!(*applied, AppliedModel::ServerDefault) {
                return Ok(SyncOutcome::Applied);
            }
        } else if matches!(&*applied, AppliedModel::Explicit(cur) if cur == desired) {
            return Ok(SyncOutcome::Applied);
        }
        let parameterized = live.model_config_id.is_some();
        let probed_catalog = if !parameterized && live.available_models.is_empty() {
            self.resolve_legacy_catalog().await
        } else {
            Vec::new()
        };
        let catalog = if !live.available_models.is_empty() {
            live.available_models.as_slice()
        } else {
            probed_catalog.as_slice()
        };
        if is_default_req {
            if let Some(default_model) = live.default_model.as_ref() {
                let effort = desired
                    .effort
                    .as_deref()
                    .or(default_model.effort.as_deref());
                let (resolved_def, eff_def) = if parameterized {
                    (default_model.model.clone(), effort.map(str::to_owned))
                } else {
                    resolve_model(&default_model.model, effort, catalog, false).unwrap_or_else(
                        || legacy_fallback_model(&default_model.model, effort, false),
                    )
                };
                *applied = AppliedModel::Unknown;
                self.apply_remote_model(live, &resolved_def, eff_def.as_deref())
                    .await?;
                *applied = if desired.effort.is_some() {
                    AppliedModel::Explicit(desired.clone())
                } else {
                    AppliedModel::ServerDefault
                };
                return Ok(SyncOutcome::Applied);
            }
            return if matches!(*applied, AppliedModel::ServerDefault) {
                Ok(SyncOutcome::Applied)
            } else {
                Ok(SyncOutcome::NeedsReconnect)
            };
        }
        let resolved = resolve_model(
            req_trimmed,
            desired.effort.as_deref(),
            catalog,
            parameterized,
        )
        .or_else(|| {
            catalog.is_empty().then(|| {
                legacy_fallback_model(req_trimmed, desired.effort.as_deref(), parameterized)
            })
        });
        let Some((resolved, effective_effort)) = resolved else {
            return Err(ProviderError::InvalidInput(format!(
                "ACP 服务端未提供匹配的模型变体: {req_trimmed}"
            )));
        };
        // 切换可能只完成部分选项，发起远端同步前统一先标脏，失败时绝不继续信任旧缓存。
        *applied = AppliedModel::Unknown;
        self.apply_remote_model(live, &resolved, effective_effort.as_deref())
            .await?;
        *applied = AppliedModel::Explicit(desired.clone());
        Ok(SyncOutcome::Applied)
    }

    fn spawn_guarded_pump(
        self: &Arc<Self>,
        rpc: Arc<JsonRpcClient>,
        inbound_rx: mpsc::Receiver<crate::stdio::jsonrpc::RpcInbound>,
    ) {
        let (state, rpc_abort, mut stopped_rx) = (
            Arc::clone(self),
            Arc::clone(&rpc),
            self.stopped_tx.subscribe(),
        );
        tokio::spawn(async move {
            let needs_abort = {
                let mut pump = std::pin::pin!(pump_inbound(state, rpc, inbound_rx));
                tokio::select! {
                    biased;
                    () = &mut pump => false,
                    () = async { let _ = stopped_rx.wait_for(|&s| s).await; } => {
                        tokio::time::timeout(STOP_DRAIN_TIMEOUT, &mut pump).await.is_err()
                    }
                }
            };
            if needs_abort {
                rpc_abort.shutdown().await;
                rpc_abort.mark_inbound_drained();
            }
        });
    }

    /// `AcpSession::drop` 入口：仅最后一个句柄释放时停机并异步清理连接与在途状态，断开强引用链。
    pub(super) fn on_session_drop(self: &Arc<Self>) {
        let mut cur = self.session_owners.load(Ordering::SeqCst);
        while cur > 0 {
            let res = self.session_owners.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
            match res {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        if cur > 1 {
            return;
        }
        self.flags.mark_stopped();
        let _ = self.stopped_tx.send(true);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let state = Arc::clone(self);
            handle.spawn(async move {
                state.conn.shutdown().await;
                state.active_steer.lock().await.take();
                state.active_prompt.lock().await.take();
                let _ = state.approvals.drain().await;
                let _ = state.questions.drain().await;
            });
        }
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

async fn or_stopped<T>(
    flags: &TurnFlags,
    rx: &mut watch::Receiver<bool>,
    fut: impl std::future::Future<Output = Result<T, ProviderError>>,
) -> Result<T, ProviderError> {
    tokio::select! {
        biased;
        () = async {
            if !flags.is_stopped() {
                let _ = rx.wait_for(|&stopped| stopped).await;
            }
        } => Err(ProviderError::Process("会话已停止".into())),
        res = fut => res,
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
        let (stopped_tx, _) = watch::channel(false);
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
            model_seq: AtomicU64::new(0),
            desired_model_seq: AtomicU64::new(0),
            known_models: Mutex::new(Vec::new()),
            probed_legacy_catalog: AtomicBool::new(false),
            permission: Mutex::new(permission),
            conn: ConnSlot::default(),
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            questions: PendingMap::default(),
            flags: TurnFlags::default(),
            stopped_tx,
            session_owners: AtomicUsize::new(0),
            active_prompt: Mutex::new(None),
            active_steer: Mutex::new(None),
        });
        (state, rx)
    }
}
