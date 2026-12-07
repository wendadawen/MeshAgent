//! 活跃会话内存态：驱动句柄、排队消息、待审批/提问列表与回合计时。

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mesh_protocol::{
    ApprovalRequest, ProviderKind, QuestionRequest, QueuedMessage, Session, SessionStatus,
};
use mesh_providers::{
    DriverSession, EgressPolicy, ProviderError, SessionLaunchSpec, build_account_env,
    default_account_id, proxy_env_vars,
};
use tokio::sync::Mutex;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::pump;

/// 进程内正在托管的会话。
pub(super) struct LiveSession {
    pub inner: Mutex<LiveState>,
    /// 串行化发消息、打断与轮次收尾，避免队列和状态交错。
    pub action: Mutex<()>,
    open_gate: Mutex<()>,
}

pub(super) struct LiveState {
    pub session: Session,
    pub driver: Option<Arc<dyn DriverSession>>,
    pub queue: VecDeque<QueuedMessage>,
    pub pending: Vec<ApprovalRequest>,
    pub pending_questions: Vec<QuestionRequest>,
    pub turn_id: Option<String>,
    /// 本轮启动时冻结的模型标签与厂商，避免运行中热切模型污染当前回合记账。
    pub turn_model_label: Option<String>,
    pub turn_provider: Option<ProviderKind>,
    pub turn_started_at: Option<Instant>,
    pub wait_started_at: Option<Instant>,
    pub wait_accumulated_ms: u64,
    /// 手动打断后，本轮结束不要自动拉起队列。
    pub hold_queue: bool,
    pub(super) driver_gen: u64,
    /// 最近一次活跃时间（用于空闲超时休眠热进程）。
    pub last_activity: Instant,
    /// 最近一次活跃的 Unix 毫秒时间戳（供前端展示闲置时长）。
    pub last_active_at: i64,
    /// 当前常驻子进程的启动时间戳（Unix 毫秒）。
    pub driver_started_at: Option<i64>,
    /// 中途切换 Agent/账号后尚未注入首轮的上下文交接文本。
    pub pending_handoff: Option<String>,
    /// 本轮正在随首条消息发送的交接文本：仅在本轮 `TurnFinished { ok: true }` 后结清，失败/打断则回滚。
    pub in_flight_handoff: Option<String>,
    /// 启动/重启后是否已校验过持久化事件流中的未完成交接（避免依赖 `external_id.is_none()` 误跳过）。
    pub handoff_checked: bool,
}

impl LiveState {
    pub(super) fn mark_wait_start(&mut self) {
        if self.wait_started_at.is_none() {
            self.wait_started_at = Some(Instant::now());
        }
    }

    pub(super) fn flush_wait_if_clear(&mut self) {
        if self.pending.is_empty()
            && self.pending_questions.is_empty()
            && let Some(started) = self.wait_started_at.take()
        {
            self.wait_accumulated_ms = self
                .wait_accumulated_ms
                .saturating_add(started.elapsed().as_millis() as u64);
        }
    }

    /// 结算本轮的 `(执行用时ms, 等待人工耗时ms)`，等待耗时不计入执行用时。
    pub(super) fn take_turn_timing(&mut self) -> (u64, u64) {
        if let Some(started) = self.wait_started_at.take() {
            self.wait_accumulated_ms = self
                .wait_accumulated_ms
                .saturating_add(started.elapsed().as_millis() as u64);
        }
        let wait_ms = std::mem::take(&mut self.wait_accumulated_ms);
        let total_ms = self
            .turn_started_at
            .take()
            .map(|t| t.elapsed().as_millis() as u64)
            .unwrap_or(0);
        (total_ms.saturating_sub(wait_ms), wait_ms)
    }
}

pub(super) fn is_busy(status: SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::Running | SessionStatus::WaitingApproval | SessionStatus::Queued
    )
}

/// 进程重启后内存里没有驱动，库里残留的运行态一律视为空闲。
pub(super) fn normalize_restarted(mut session: Session) -> Session {
    if is_busy(session.status) {
        session.status = SessionStatus::Idle;
        session.updated_at = now_ms();
    }
    session
}

impl LiveSession {
    pub(super) fn new(session: Session) -> Self {
        let last_active_at = session.updated_at;
        Self {
            inner: Mutex::new(LiveState {
                session,
                driver: None,
                queue: VecDeque::new(),
                pending: Vec::new(),
                pending_questions: Vec::new(),
                turn_id: None,
                turn_model_label: None,
                turn_provider: None,
                turn_started_at: None,
                wait_started_at: None,
                wait_accumulated_ms: 0,
                hold_queue: false,
                driver_gen: 0,
                last_activity: Instant::now(),
                last_active_at,
                driver_started_at: None,
                pending_handoff: None,
                in_flight_handoff: None,
                handoff_checked: false,
            }),
            action: Mutex::new(()),
            open_gate: Mutex::new(()),
        }
    }

    /// 懒加载或按 `external_id` 恢复底层驱动，并只启动一路事件泵。
    pub(super) async fn ensure_driver(
        self: &Arc<Self>,
        engine: &Engine,
    ) -> Result<(), SessionError> {
        let _gate = self.open_gate.lock().await;
        if engine
            .shutting_down
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(SessionError::Provider(
                "Hub 正在停机，已拒绝启动新进程".into(),
            ));
        }
        if self.inner.lock().await.driver.is_some() {
            return Ok(());
        }
        let session = self.inner.lock().await.session.clone();
        let provider = engine.providers.get(session.provider).ok_or_else(|| {
            SessionError::Provider(format!("未注册厂商: {}", session.provider.as_str()))
        })?;
        let cwd = engine.resolve_working_dir(&session).await?;
        let env = resolve_launch_env(engine, &session).await?;
        let auto_compact = load_provider_auto_compact(engine, session.provider).await?;
        let mcp_servers = engine
            .store
            .list_external_mcps()
            .await
            .map_err(|err| SessionError::Storage(err.to_string()))?;
        let spec = SessionLaunchSpec {
            session_id: session.id.clone(),
            cwd,
            model: session.model.clone(),
            effort: session.effort.clone(),
            fast: session.fast,
            thinking: session.thinking,
            permission: session.permission,
            external_id: session.external_id.clone(),
            env,
            mcp_servers,
            auto_compact,
        };
        let (boxed, rx) = provider.open(spec.clone()).await.map_err(provider_err)?;
        let driver: Arc<dyn DriverSession> = Arc::from(boxed);
        // 打开期间若并发修改了模型或权限，挂入驱动前补同步，杜绝 UI 与底层热进程参数失配。
        let drift = {
            let state = self.inner.lock().await;
            let s = &state.session;
            let model_drift = (s.model != spec.model
                || s.effort != spec.effort
                || s.fast != spec.fast
                || s.thinking != spec.thinking)
                .then(|| (s.model.clone(), s.effort.clone(), s.fast, s.thinking));
            let perm_drift = (s.permission != spec.permission).then_some(s.permission);
            (model_drift, perm_drift)
        };
        if let Some((model, effort, fast, thinking)) = drift.0 {
            let _ = driver
                .set_model(&model, effort.as_deref(), fast, thinking)
                .await;
        }
        if let Some(perm) = drift.1 {
            let _ = driver.set_permission(perm).await;
        }
        let alive_now = driver.process_status().await.alive;
        let now = now_ms();
        let (generation, session_to_emit) = {
            let mut state = self.inner.lock().await;
            if engine
                .shutting_down
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                drop(state);
                stop_driver(driver).await;
                return Err(SessionError::Provider(
                    "Hub 正在停机，已取消启动新进程".into(),
                ));
            }
            if state.driver.is_some() {
                drop(state);
                stop_driver(driver).await;
                return Ok(());
            }
            state.driver_gen = state.driver_gen.saturating_add(1);
            let generation = state.driver_gen;
            state.driver = Some(Arc::clone(&driver));
            state.last_activity = Instant::now();
            state.last_active_at = now;
            let emit = if alive_now && !state.session.process_alive {
                state.session.process_alive = true;
                state.driver_started_at = Some(now);
                Some(state.session.clone())
            } else {
                None
            };
            (generation, emit)
        };
        if let Some(session) = session_to_emit {
            let _ = crate::sessions::turn::publish_session(engine, &session).await;
        }
        let engine = engine.clone();
        let live = Arc::clone(self);
        tokio::spawn(async move {
            pump::run_pump(rx, engine, live, generation).await;
        });
        Ok(())
    }

    pub(super) async fn touch(&self) {
        let mut state = self.inner.lock().await;
        state.last_activity = Instant::now();
        state.last_active_at = now_ms();
    }

    pub(super) async fn detach_if_idle(&self, engine: &Engine, min_idle: Option<Duration>) -> bool {
        let _action = match min_idle {
            Some(_) => match self.action.try_lock() {
                Ok(guard) => guard,
                Err(_) => return false,
            },
            None => self.action.lock().await,
        };
        self.detach_if_idle_locked(engine, min_idle).await
    }

    /// 在调用方已持有 `self.action` 锁的前提下，空闲时卸载并停止底层驱动（避免事件泵自死锁）。
    pub(super) async fn detach_if_idle_locked(
        &self,
        engine: &Engine,
        min_idle: Option<Duration>,
    ) -> bool {
        let (driver, session_to_emit) = {
            let mut state = self.inner.lock().await;
            if state.driver.is_none()
                || is_busy(state.session.status)
                || !state.queue.is_empty()
                || !state.pending.is_empty()
                || !state.pending_questions.is_empty()
            {
                return false;
            }
            if let Some(limit) = min_idle
                && state.last_activity.elapsed() < limit
            {
                return false;
            }
            state.driver_gen = state.driver_gen.saturating_add(1);
            state.driver_started_at = None;
            let emit = if state.session.process_alive {
                state.session.process_alive = false;
                Some(state.session.clone())
            } else {
                None
            };
            (state.driver.take(), emit)
        };
        if let Some(driver) = driver {
            stop_driver(driver).await;
            if let Some(session) = session_to_emit {
                let _ = crate::sessions::turn::publish_session(engine, &session).await;
            }
            return true;
        }
        false
    }

    pub(super) async fn force_stop(&self) {
        let driver = {
            let mut state = self.inner.lock().await;
            state.driver_gen = state.driver_gen.saturating_add(1);
            state.session.process_alive = false;
            state.driver_started_at = None;
            state.driver.take()
        };
        if let Some(driver) = driver {
            stop_driver(driver).await;
        }
    }
}

pub(super) fn queue_snapshot(queue: &VecDeque<QueuedMessage>) -> Vec<QueuedMessage> {
    queue.iter().cloned().collect()
}

async fn stop_driver(driver: Arc<dyn DriverSession>) {
    if let Err(err) = driver.stop().await {
        tracing::warn!("关闭多余驱动失败: {err}");
    }
}

pub(super) fn provider_err(err: ProviderError) -> SessionError {
    match err {
        ProviderError::EgressBlocked(detail) => SessionError::EgressBlocked(detail),
        other => SessionError::Provider(other.to_string()),
    }
}

/// 按会话绑定的账号（或厂商默认登录策略）拼装隔离环境变量与 fail-closed 代理桥。
async fn resolve_launch_env(
    engine: &Engine,
    session: &Session,
) -> Result<Vec<(String, String)>, SessionError> {
    let accounts = engine
        .store
        .list_accounts()
        .await
        .map_err(engine::map_store)?;
    let default_id = default_account_id(session.provider);
    let profile = match session.account_id.as_deref() {
        Some(id) => match accounts.into_iter().find(|a| a.id == id) {
            Some(found) => found,
            None => {
                return Err(SessionError::EgressBlocked(
                    "该会话绑定的账号已被删除，请先切换到可用账号再继续".into(),
                ));
            }
        },
        None => match accounts.into_iter().find(|a| a.id == default_id) {
            Some(found) => found,
            None => return Ok(Vec::new()),
        },
    };

    let secret = engine
        .store
        .get_account_secret(&profile.id)
        .await
        .map_err(engine::map_store)?;
    let mut env = build_account_env(&profile, secret.as_deref()).map_err(provider_err)?;

    let policy = if profile.block_cn_direct {
        EgressPolicy::ProxyOnly
    } else {
        EgressPolicy::AllowDirect
    };
    if profile.block_cn_direct || profile.proxy_url.is_some() {
        let resolved = engine
            .egress
            .resolve(profile.proxy_url.as_deref(), policy)
            .await
            .map_err(provider_err)?;
        if let Some(local_url) = resolved.local_http_url {
            env.extend(proxy_env_vars(&local_url));
        }
    }
    Ok(env)
}

/// 读取 Hub 为指定厂商持久化的自动压缩策略（未配置时返回 `None`）。
async fn load_provider_auto_compact(
    engine: &Engine,
    provider: ProviderKind,
) -> Result<Option<String>, SessionError> {
    let raw = engine
        .store
        .get_meta("hub_auto_compact")
        .await
        .map_err(engine::map_store)?;
    let map: std::collections::BTreeMap<ProviderKind, String> = raw
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    Ok(map
        .get(&provider)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty()))
}
