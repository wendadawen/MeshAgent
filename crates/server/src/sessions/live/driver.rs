//! 活跃会话驱动生命周期：冷启动预检、懒加载与预热、变更作废重试以及空闲/强制退役。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use mesh_protocol::{PermissionMode, Session};
use mesh_providers::{DriverSession, SessionLaunchSpec};

use super::persist::{STOP_DRIVER_TIMEOUT, stop_driver, stop_driver_bounded};
use super::{LiveSession, LiveState, is_busy, provider_err};
use crate::sessions::SessionError;
use crate::sessions::engine::Engine;
use crate::sessions::pump;
use crate::util::now_ms;

/// 冷启动窗口内会话参数被改动或驱动被并发回收时，重新拉起驱动的最大重试次数。
pub(in crate::sessions) const MAX_LAUNCH_RETRIES: usize = 2;

impl LiveSession {
    /// 锁外预热驱动后获取 `self.action` 锁并复核驱动仍在线；若间隙期被并发休眠/回收摘除则有界重试（消除 TOCTOU）。
    pub(in crate::sessions) async fn ensure_driver_and_lock<'a>(
        self: &'a Arc<Self>,
        engine: &'a Engine,
    ) -> Result<tokio::sync::MutexGuard<'a, ()>, SessionError> {
        for _ in 0..=MAX_LAUNCH_RETRIES {
            self.ensure_driver(engine).await?;
            let action = self.action.lock().await;
            let mut state = self.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if state.driver.is_some() {
                state.mark_active(now_ms());
                drop(state);
                return Ok(action);
            }
        }
        Err(SessionError::Provider("会话驱动未就绪".into()))
    }

    /// 预检本次发消息是否需要冷启动或重建驱动（调用方持 `self.action`，本身无副作用；
    /// 冷启动提交时由 `reserve_turn` 原子摘除旧脏驱动，其余直接拉起路径由 `ensure_driver` 退役）。
    pub(in crate::sessions) async fn prepare_cold_launch(
        &self,
        engine: &Engine,
    ) -> Result<bool, SessionError> {
        if engine.is_shutting_down() {
            return Err(shutting_down_err());
        }
        let session = self.inner.lock().await.session.clone();
        let auto_compact = engine.resolved_auto_compact(&session).await;
        let claude_cache_ttl = engine.resolved_claude_cache_ttl(&session).await;
        let driver = {
            let state = self.inner.lock().await;
            state.driver.clone().filter(|_| {
                state.driver_matches_config(&auto_compact, &claude_cache_ttl)
                    && (state.session.process_alive || state.session.external_id.is_none())
            })
        };
        if let Some(driver) = driver
            && self.driver_init.try_lock().is_ok()
            && driver.ready_for_turn().await
        {
            return Ok(false);
        }
        if engine.providers.get(session.provider).is_none() {
            return Err(unregistered_provider_err(session.provider));
        }
        let _ = engine.resolve_working_dir(&session).await?;
        Ok(true)
    }

    /// 懒加载或按 `external_id` 恢复底层驱动并启动事件泵（由 `driver_init` 互斥，不占 `self.action`）。
    pub(in crate::sessions) fn ensure_driver<'a>(
        self: &'a Arc<Self>,
        engine: &'a Engine,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionError>> + Send + 'a>> {
        self.ensure_driver_inner(engine, None, false)
    }

    /// 手动唤醒及压缩均在操作锁外预热并等待启动事件。
    pub(in crate::sessions) fn ensure_driver_warm<'a>(
        self: &'a Arc<Self>,
        engine: &'a Engine,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionError>> + Send + 'a>> {
        self.ensure_driver_inner(engine, None, true)
    }

    /// 带可选冷启动轮次绑定地拉起驱动：若绑定轮次已停止或替换，立即取消而不重试。
    pub(in crate::sessions) fn ensure_driver_for_turn<'a>(
        self: &'a Arc<Self>,
        engine: &'a Engine,
        expected_turn_id: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionError>> + Send + 'a>> {
        self.ensure_driver_inner(engine, expected_turn_id, false)
    }

    fn ensure_driver_inner<'a>(
        self: &'a Arc<Self>,
        engine: &'a Engine,
        expected_turn_id: Option<&'a str>,
        force_warm_up: bool,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionError>> + Send + 'a>> {
        Box::pin(async move {
            let mut drain = self.draining.subscribe();
            let mut cancelled = if let Some(id) = expected_turn_id {
                let state = self.inner.lock().await;
                let sender = state
                    .current_turn
                    .as_ref()
                    .filter(|t| t.id == id)
                    .and_then(|t| t.initializing.as_ref())
                    .ok_or(SessionError::Idle)?;
                Some(sender.subscribe())
            } else {
                None
            };
            for _ in 0..=MAX_LAUNCH_RETRIES {
                let ready = tokio::select! {
                    biased;
                    _=async{let _=drain.wait_for(|v|*v).await;}=>return Err(shutting_down_err()),
                    _=async{if let Some(rx)=cancelled.as_mut(){let _=rx.changed().await;}}, if cancelled.is_some()=>return Err(SessionError::Idle),
                    result=self.ensure_driver_once(engine,expected_turn_id,force_warm_up)=>result?,
                };
                if ready {
                    return Ok(());
                }
            }
            Err(SessionError::Provider(
                "会话参数持续变更，已取消启动新进程".into(),
            ))
        })
    }

    /// 单次拉起尝试：`Ok(true)` 表示驱动就绪，`Ok(false)` 表示期间参数变更需有界重试。
    async fn ensure_driver_once(
        self: &Arc<Self>,
        engine: &Engine,
        expected_turn_id: Option<&str>,
        force_warm_up: bool,
    ) -> Result<bool, SessionError> {
        let _init = self.driver_init.lock().await;
        if engine.is_shutting_down() {
            return Err(shutting_down_err());
        }
        let mut session = self.inner.lock().await.session.clone();
        // 防御纵深（fail-closed）：父会话已非 Auto、缺失或查询失败时绝不以 Auto 冷启/重启子会话。
        let parent_forces_ask = if session.permission == PermissionMode::Auto
            && let Some(parent_id) = session.parent_id.as_deref()
        {
            match engine.store.get_session(parent_id).await {
                Ok(Some(parent)) => parent.permission != PermissionMode::Auto,
                Ok(None) => true,
                Err(err) => return Err(crate::sessions::engine::map_store(err)),
            }
        } else {
            false
        };
        let auto_compact = engine.resolved_auto_compact(&session).await;
        let claude_cache_ttl = engine.resolved_claude_cache_ttl(&session).await;
        enum PreLaunch {
            Ready,
            Warm(Arc<dyn DriverSession>, u64),
            Relaunch(Box<super::TakenDriver>, u64),
        }
        let pre = {
            let mut state = self.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if expected_turn_id.is_some_and(|tid| state.turn_id() != Some(tid)) {
                return Err(SessionError::Idle);
            }
            // 冷启动回合尚未投递给驱动，旧脏驱动不算在用，必须允许就地退役重建；异步提问不阻塞驱动重建。
            let in_use = !state.cold_launching()
                && (is_busy(state.session.status)
                    || !state.pending.is_empty()
                    || state.has_blocking_questions());
            if state.driver.is_some() && in_use {
                PreLaunch::Ready
            } else {
                // 在 `!in_use` 单一临界区内原子复核并钳制（覆盖 cold_launching 与 has_pending_work 重启）。
                let mut clamped_to_ask = false;
                if parent_forces_ask && state.session.permission == PermissionMode::Auto {
                    tracing::warn!(
                        session_id = %session.id,
                        parent_id = session.parent_id.as_deref().unwrap_or_default(),
                        "父会话已非 Auto 或缺失，子会话冷启/重启权限强制收口为 Ask"
                    );
                    state.session.permission = PermissionMode::Ask;
                    if state.driver.is_none() {
                        state.driver_gen = state.driver_gen.saturating_add(1);
                    }
                    session.permission = PermissionMode::Ask;
                    clamped_to_ask = true;
                }
                if !clamped_to_ask && state.driver_matches_config(&auto_compact, &claude_cache_ttl)
                {
                    if !force_warm_up && session.external_id.is_none() {
                        PreLaunch::Ready
                    } else if let Some(driver) = state.driver.clone() {
                        PreLaunch::Warm(driver, state.driver_gen)
                    } else {
                        state.mcp_dirty = false;
                        PreLaunch::Relaunch(Box::new((None, None)), state.driver_gen)
                    }
                } else {
                    state.mcp_dirty = false;
                    let taken = if state.driver.is_some() {
                        state.take_driver()
                    } else {
                        (None, None)
                    };
                    PreLaunch::Relaunch(Box::new(taken), state.driver_gen)
                }
            }
        };
        let (taken, start_gen) = match pre {
            PreLaunch::Ready => return Ok(true),
            PreLaunch::Warm(driver, gen_before) => {
                if driver.ready_for_turn().await {
                    return Ok(true);
                }
                let mut state = self.inner.lock().await;
                if state.driver_gen != gen_before {
                    return Ok(false);
                }
                let taken = state.take_driver();
                (taken, state.driver_gen)
            }
            PreLaunch::Relaunch(taken, start_gen) => (*taken, start_gen),
        };
        // 摘除后立即退役并持久化 `process_alive=false` 快照，后续任一早期失败都不会丢失。
        self.retire_and_persist(engine, taken, false).await;
        let provider = engine
            .providers
            .get(session.provider)
            .ok_or_else(|| unregistered_provider_err(session.provider))?;
        let cwd = engine.resolve_working_dir(&session).await?;
        let mut mcp_servers = engine
            .store
            .list_external_mcps()
            .await
            .map_err(|err| SessionError::Storage(err.to_string()))?;
        let extra_provider = engine.extra_mcps.read().await.clone();
        if let Some(provider) = extra_provider {
            let snapshot = session.clone();
            let directory = cwd.clone();
            let browser = engine.browser_mcp_enabled();
            let extra =
                tokio::task::spawn_blocking(move || provider(&snapshot, &directory, browser))
                    .await
                    .map_err(|err| SessionError::Provider(format!("加载内置工具失败：{err}")))?;

            if !extra.is_empty() {
                let reserved: std::collections::HashSet<String> = extra
                    .iter()
                    .map(|s| s.name.trim().to_ascii_lowercase())
                    .collect();
                mcp_servers.retain(|s| !reserved.contains(&s.name.trim().to_ascii_lowercase()));
                mcp_servers.extend(extra);
            }
        }
        let system_prompt = Some(crate::sessions::prompt::build_system_prompt(
            &session,
            &mcp_servers,
        ));
        let spec = SessionLaunchSpec {
            cwd,
            model: session.model.clone(),
            effort: session.effort.clone(),
            fast: session.fast,
            thinking: session.thinking,
            context_tier: session.context_tier.clone(),
            permission: session.permission,
            external_id: session.external_id.clone(),
            mcp_servers,
            auto_compact: auto_compact.clone(),
            claude_cache_ttl,
            system_prompt,
        };
        let (boxed, rx) = match provider.open(spec).await {
            Ok(pair) => pair,
            Err(err) => return Err(provider_err(err)),
        };
        let driver: Arc<dyn DriverSession> = Arc::from(boxed);
        let mut driver_guard = UninstalledDriverGuard::new(Arc::clone(&driver));
        if force_warm_up || session.external_id.is_some() {
            // 装入驱动前先完成预热确认：失败立即有界回收不留死句柄，防卡死 `driver_init` 锁。
            if let Err(err) = driver.warm_up().await {
                stop_driver_bounded(driver, STOP_DRIVER_TIMEOUT).await;
                driver_guard.disarm();
                return Err(provider_err(err));
            }
        }
        let alive_now = driver.process_status().await.alive;
        let (latest_auto_compact, latest_cache_ttl) = {
            let (provider_kind, context_limit, is_child) = {
                let state = self.inner.lock().await;
                (
                    state.session.provider,
                    state.session.context_limit,
                    state.session.parent_id.is_some(),
                )
            };
            (
                engine
                    .resolved_auto_compact_for(provider_kind, context_limit)
                    .await,
                engine
                    .resolved_claude_cache_ttl_for(provider_kind, is_child)
                    .await,
            )
        };
        let now = now_ms();
        let drain = self.draining.subscribe();
        let post_check = {
            let mut state = self.inner.lock().await;
            if engine.is_shutting_down() {
                Err(Err(shutting_down_err()))
            } else if expected_turn_id.is_some_and(|tid| state.turn_id() != Some(tid)) {
                Err(Err(SessionError::Idle))
            } else if launch_obsolete(
                &state,
                &session,
                start_gen,
                &auto_compact,
                &latest_auto_compact,
                &claude_cache_ttl,
                &latest_cache_ttl,
            ) {
                Err(Ok(false))
            } else if state.driver.is_some() {
                Err(Ok(true))
            } else {
                state.driver_gen = state.driver_gen.saturating_add(1);
                let generation = state.driver_gen;
                state.driver = Some(Arc::clone(&driver));
                driver_guard.disarm();
                state.applied_auto_compact = auto_compact;
                state.applied_claude_cache_ttl = claude_cache_ttl;
                state.mark_active(now);
                if alive_now {
                    state.driver_started_at.get_or_insert(now);
                } else {
                    state.driver_started_at = None;
                }
                let emit = (state.session.process_alive != alive_now).then(|| {
                    state.session.process_alive = alive_now;
                    state.snapshot()
                });
                Ok((generation, emit))
            }
        };
        let (generation, session_to_emit) = match post_check {
            Ok(installed) => installed,
            Err(outcome) => {
                stop_driver_bounded(driver, STOP_DRIVER_TIMEOUT).await;
                driver_guard.disarm();
                return outcome;
            }
        };
        let (startup_tx, startup_rx) = if !rx.is_empty() {
            let (tx, wait_rx) = tokio::sync::oneshot::channel();
            (Some(tx), Some(wait_rx))
        } else {
            (None, None)
        };
        // 驱动已装入 `LiveState` 后立即启动事件泵，避免在后续 `persist_snapshot().await` 取消时丢失 `rx`。
        let pump_engine = engine.clone();
        let live = Arc::clone(self);
        tokio::spawn(async move {
            pump::run_pump(rx, pump_engine, live, generation, Some((startup_tx, drain))).await;
        });
        if let Some((rev, session)) = session_to_emit
            && let Err(err) = self.persist_snapshot(engine, rev, &session, None).await
        {
            tracing::warn!(session_id = %session.id, "持久化驱动上线快照失败: {err}");
        }
        if let Some(wait_rx) = startup_rx {
            let _ = wait_rx.await;
        }
        Ok(self.inner.lock().await.driver_gen == generation)
    }
}

fn launch_obsolete(
    state: &LiveState,
    expected: &Session,
    start_gen: u64,
    expected_auto_compact: &Option<String>,
    latest_auto_compact: &Option<String>,
    expected_cache_ttl: &Option<mesh_protocol::ClaudeCacheTtlConfig>,
    latest_cache_ttl: &Option<mesh_protocol::ClaudeCacheTtlConfig>,
) -> bool {
    let s = &state.session;
    let same_session = s.provider == expected.provider
        && s.permission == expected.permission
        && s.fast == expected.fast
        && s.thinking == expected.thinking
        && s.model == expected.model
        && s.effort == expected.effort
        && s.context_tier == expected.context_tier
        && s.external_id == expected.external_id
        && s.cwd == expected.cwd;
    state.driver_gen != start_gen
        || state.mcp_dirty
        || s.archived
        || !same_session
        || latest_auto_compact != expected_auto_compact
        || latest_cache_ttl != expected_cache_ttl
}

/// 驱动尚未装入 `LiveState` 前的取消安全守卫：
/// 若 `ensure_driver_once` 在 `warm_up()`、`process_status()` 等任意挂起点被取消，
/// 析构时异步派发 `stop_driver` 回收子进程与临时资源，避免句柄与进程泄漏。
struct UninstalledDriverGuard {
    driver: Option<Arc<dyn DriverSession>>,
    runtime: Option<tokio::runtime::Handle>,
}

impl UninstalledDriverGuard {
    fn new(driver: Arc<dyn DriverSession>) -> Self {
        Self {
            driver: Some(driver),
            runtime: tokio::runtime::Handle::try_current().ok(),
        }
    }

    fn disarm(&mut self) {
        self.driver = None;
    }
}

impl Drop for UninstalledDriverGuard {
    fn drop(&mut self) {
        let Some(driver) = self.driver.take() else {
            return;
        };
        let handle = self
            .runtime
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok());
        if let Some(handle) = handle {
            handle.spawn(stop_driver(driver));
        }
    }
}

fn shutting_down_err() -> SessionError {
    SessionError::Provider("Hub 正在停机，已拒绝启动新进程".into())
}

fn unregistered_provider_err(kind: mesh_protocol::ProviderKind) -> SessionError {
    SessionError::Provider(format!("未注册厂商: {}", kind.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::test_support::{TestHub, TestResult};
    use mesh_protocol::{ApprovalDecision, PermissionMode, ProviderInfo, ProviderKind};
    use mesh_providers::{
        DriverEvent, DriverProcessStatus, MockDriver, ProviderError, SessionDriver, TurnInput,
    };
    use std::time::Duration;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn ensure_driver_bounds_hung_stop_when_warm_up_fails() -> TestResult {
        struct HungStopWarmFailDriver;
        #[async_trait::async_trait]
        impl DriverSession for HungStopWarmFailDriver {
            async fn warm_up(&self) -> Result<(), ProviderError> {
                Err(ProviderError::Process("模拟预热失败".into()))
            }
            async fn send_turn(&self, _: TurnInput) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn steer(&self, _: &TurnInput) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn interrupt(&self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn compact(&self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn respond_approval(
                &self,
                _: &str,
                _: ApprovalDecision,
            ) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn respond_question(
                &self,
                _: &str,
                _: &[mesh_protocol::QuestionAnswer],
            ) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn set_model(
                &self,
                _: &str,
                _: Option<&str>,
                _: bool,
                _: bool,
                _: Option<&str>,
            ) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn set_permission(&self, _: PermissionMode) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn process_status(&self) -> DriverProcessStatus {
                DriverProcessStatus {
                    alive: false,
                    pid: None,
                }
            }
            async fn stop(&self) -> Result<(), ProviderError> {
                std::future::pending::<()>().await;
                Ok(())
            }
        }

        struct HungStopProvider;
        #[async_trait::async_trait]
        impl SessionDriver for HungStopProvider {
            fn kind(&self) -> ProviderKind {
                ProviderKind::Mock
            }
            async fn probe(&self) -> ProviderInfo {
                MockDriver::new().probe().await
            }
            async fn open(
                &self,
                _: SessionLaunchSpec,
            ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError>
            {
                let (_tx, rx) = mpsc::unbounded_channel();
                Ok((Box::new(HungStopWarmFailDriver), rx))
            }
        }

        let hub = TestHub::with_drivers("hung-stop", vec![Arc::new(HungStopProvider)]).await?;
        let s = hub
            .create_session(ProviderKind::Mock, None, None, None)
            .await?;
        let live = hub.manager.live_for(&s.id).await?;
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            live.ensure_driver_warm(&hub.manager.engine),
        )
        .await
        .map_err(|_| "ensure_driver_warm 不得被挂死的 stop() 永久阻塞")?;
        assert!(matches!(res, Err(SessionError::Provider(_))));
        assert!(live.driver_init.try_lock().is_ok());
        Ok(())
    }
}
