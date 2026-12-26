//! 活跃会话驱动生命周期：冷启动预检、懒加载与预热、变更作废重试以及空闲/强制退役。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use mesh_protocol::Session;
use mesh_providers::{DriverSession, SessionLaunchSpec};

use super::persist::stop_driver;
use super::{LiveSession, LiveState, is_busy, provider_err};
use crate::sessions::SessionError;
use crate::sessions::engine::Engine;
use crate::sessions::pump;
use crate::util::now_ms;

/// 冷启动窗口内会话参数被改动时，重新拉起驱动的最大重试次数。
const MAX_LAUNCH_RETRIES: usize = 2;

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
        if self.inner.lock().await.driver_matches_config(&auto_compact) {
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
        self.ensure_driver_inner(engine, None, false, false)
    }

    /// 手动唤醒专用：在装入驱动前强制执行 `warm_up()`，预热失败立即回收驱动绝不残留坏句柄（可由调用方持 `action` 锁）。
    pub(in crate::sessions) fn ensure_driver_warm<'a>(
        self: &'a Arc<Self>,
        engine: &'a Engine,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionError>> + Send + 'a>> {
        self.ensure_driver_inner(engine, None, true, false)
    }

    /// 压缩专用：在未持 `action` 锁的前提下预热驱动并等待启动期事件（如 `SessionReset`）泵完。
    pub(in crate::sessions) fn ensure_driver_warm_settled<'a>(
        self: &'a Arc<Self>,
        engine: &'a Engine,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionError>> + Send + 'a>> {
        self.ensure_driver_inner(engine, None, true, true)
    }

    /// 带可选冷启动轮次绑定地拉起驱动：若绑定轮次已停止或替换，立即取消而不重试。
    pub(in crate::sessions) fn ensure_driver_for_turn<'a>(
        self: &'a Arc<Self>,
        engine: &'a Engine,
        expected_turn_id: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionError>> + Send + 'a>> {
        let wait_startup = expected_turn_id.is_some();
        self.ensure_driver_inner(engine, expected_turn_id, false, wait_startup)
    }

    fn ensure_driver_inner<'a>(
        self: &'a Arc<Self>,
        engine: &'a Engine,
        expected_turn_id: Option<&'a str>,
        force_warm_up: bool,
        wait_startup: bool,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionError>> + Send + 'a>> {
        Box::pin(async move {
            for _ in 0..=MAX_LAUNCH_RETRIES {
                if self
                    .ensure_driver_once(engine, expected_turn_id, force_warm_up, wait_startup)
                    .await?
                {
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
        wait_startup: bool,
    ) -> Result<bool, SessionError> {
        let _init = self.driver_init.lock().await;
        if engine.is_shutting_down() {
            return Err(shutting_down_err());
        }
        let session = self.inner.lock().await.session.clone();
        let auto_compact = engine.resolved_auto_compact(&session).await;
        let existing_to_warm = {
            let state = self.inner.lock().await;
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
                return Ok(true);
            }
            if state.driver_matches_config(&auto_compact) {
                if !force_warm_up {
                    return Ok(true);
                }
                state.driver.clone().map(|d| (d, state.driver_gen))
            } else {
                None
            }
        };
        if let Some((driver, gen_before)) = existing_to_warm {
            if driver.process_status().await.alive {
                return Ok(true);
            }
            if let Err(err) = driver.warm_up().await {
                let taken = {
                    let mut state = self.inner.lock().await;
                    if state.driver_gen == gen_before && state.can_detach_driver() {
                        state.take_driver()
                    } else {
                        (None, None)
                    }
                };
                self.retire_and_persist(engine, taken, true).await;
                return Err(provider_err(err));
            }
            return Ok(true);
        }

        let (taken, start_gen) = {
            let mut state = self.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if expected_turn_id.is_some_and(|tid| state.turn_id() != Some(tid)) {
                return Err(SessionError::Idle);
            }
            state.mcp_dirty = false;
            let taken = if state.driver.is_some() {
                state.take_driver()
            } else {
                (None, None)
            };
            (taken, state.driver_gen)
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
        if let Some(provider) = engine.extra_mcps.read().await.as_ref() {
            let extra = provider(&session, &cwd, engine.browser_mcp_enabled());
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
            system_prompt,
        };
        let (boxed, rx) = match provider.open(spec).await {
            Ok(pair) => pair,
            Err(err) => return Err(provider_err(err)),
        };
        let driver: Arc<dyn DriverSession> = Arc::from(boxed);
        let mut driver_guard = UninstalledDriverGuard::new(Arc::clone(&driver));
        if force_warm_up || session.external_id.is_some() {
            // 装入驱动前先完成预热确认：失败立即回收不留死句柄；启动期事件留在 rx 内交事件泵顺序处理。
            if let Err(err) = driver.warm_up().await {
                stop_driver(driver).await;
                driver_guard.disarm();
                return Err(provider_err(err));
            }
        }
        let alive_now = driver.process_status().await.alive;
        let latest_auto_compact = {
            let (provider_kind, context_limit) = {
                let state = self.inner.lock().await;
                (state.session.provider, state.session.context_limit)
            };
            engine
                .resolved_auto_compact_for(provider_kind, context_limit)
                .await
        };
        let now = now_ms();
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
                stop_driver(driver).await;
                driver_guard.disarm();
                return outcome;
            }
        };
        let (startup_tx, startup_rx) = if wait_startup && !rx.is_empty() {
            let (tx, wait_rx) = tokio::sync::oneshot::channel();
            (Some(tx), Some(wait_rx))
        } else {
            (None, None)
        };
        // 驱动已装入 `LiveState` 后立即启动事件泵，避免在后续 `persist_snapshot().await` 取消时丢失 `rx`。
        let pump_engine = engine.clone();
        let live = Arc::clone(self);
        tokio::spawn(async move {
            pump::run_pump(rx, pump_engine, live, generation, startup_tx).await;
        });
        if let Some((rev, session)) = session_to_emit
            && let Err(err) = self.persist_snapshot(engine, rev, &session, None).await
        {
            tracing::warn!(session_id = %session.id, "持久化驱动上线快照失败: {err}");
        }
        drop(_init);
        if let Some(wait_rx) = startup_rx {
            let _ = wait_rx.await;
        }
        Ok(true)
    }
}

fn launch_obsolete(
    state: &LiveState,
    expected: &Session,
    start_gen: u64,
    expected_auto_compact: &Option<String>,
    latest_auto_compact: &Option<String>,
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
