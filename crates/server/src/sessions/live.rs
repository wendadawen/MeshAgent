//! 活跃会话内存态：驱动句柄、排队消息、待审批/提问列表与回合计时。

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mesh_protocol::{
    ApprovalRequest, ProviderKind, QuestionRequest, QueuedMessage, Session, SessionStatus,
};
use mesh_providers::{DriverSession, ProviderError, SessionLaunchSpec};
use tokio::sync::Mutex;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::handoff::PendingHandoff;
use crate::sessions::pump;

/// 进程内正在托管的会话。
pub(super) struct LiveSession {
    pub inner: Mutex<LiveState>,
    /// 串行化发消息、打断、参数变更与轮次收尾，避免队列和状态交错。
    pub action: Mutex<()>,
    /// 串行化底层 CLI 驱动拉起与预热，不占 `action` 锁，确保冷启动期间打断与排队立即响应。
    pub driver_init: Mutex<()>,
}

pub(super) struct LiveState {
    pub session: Session,
    pub driver: Option<Arc<dyn DriverSession>>,
    pub queue: VecDeque<QueuedMessage>,
    /// 系统唤醒专用队列：不混入用户排队消息胶囊、出队保持 `TurnKind::System`，且不受手动打断 `hold_queue` 搁置。
    pub system_queue: VecDeque<String>,
    /// 忙时提升待立刻发出的单条排队消息：当前轮次收尾后优先启动，不连带放行其余搁置排队。
    pub promoted_next: Option<QueuedMessage>,
    pub pending: Vec<ApprovalRequest>,
    pub pending_questions: Vec<QuestionRequest>,
    pub turn_id: Option<String>,
    /// 仅本轮由父会话派发。子会话本身不代表本轮消息的来源。
    pub dispatched: bool,
    /// 本轮真实用户消息在 Hub 的序号。系统唤醒、手动压缩没有用户输入。
    pub turn_input_seq: Option<u64>,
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
    /// 中途切换 Agent 后尚未注入首轮的上下文交接文本。
    pub pending_handoff: Option<PendingHandoff>,
    /// 本轮正在随首条消息发送的交接文本：仅在本轮 `TurnFinished { ok: true }` 或产生实际进展后手动打断时结清。
    pub in_flight_handoff: Option<PendingHandoff>,
    /// 本轮是否已在原生线程产生实际输出或工具进展（用于区分已接收交接后的手动打断与未起步失败）。
    pub turn_progressed: bool,
    /// 本轮是否正处于冷启动后台预热阶段（尚未发往底层驱动），用于区分正常冷启动打断与驱动异常丢失。
    pub cold_launching: bool,
    /// 外部 MCP 或总控 MCP 挂载状态发生变化，空闲态下轮启动前自动无感重建热进程。
    pub mcp_dirty: bool,
    /// 当前存活驱动启动时实际传入的自动压缩参数，用于窗口确认或切模型后重建驱动。
    pub applied_auto_compact: Option<String>,
    /// 本轮执行中发生切模型/切档位，收尾时清零 `context_limit`，防旧模型尾包污染新模型。
    pub reset_context_on_finish: bool,
    /// Hub 内部维护的跨 Agent / 断线交接断点序号（与 `sessions.handoff_after_seq` 同步，不下发客户端）。
    pub handoff_after_seq: Option<u64>,
    handoff_dirty: bool,
}

/// 单轮收尾结算结果（供正常结束、启动失败与驱动异常退出三条路径共享，避免状态遗漏）。
pub(super) struct FinishedTurn {
    pub session: Session,
    pub turn_id: String,
    pub model_label: String,
    pub provider: ProviderKind,
    pub duration_ms: u64,
    pub wait_ms: u64,
    pub hold_queue: bool,
    pub reset_failed_handoff_driver: bool,
    pub handoff_after_seq_update: Option<Option<u64>>,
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

    /// 轮次未确认时保留最早断点，下次由本会话的事件重建输入，不根据原生 ID 猜测。
    pub(super) fn preserve_turn_input(&mut self) {
        if let Some(seq) = self.turn_input_seq
            && self.handoff_after_seq.is_none()
        {
            self.handoff_after_seq = Some(seq.saturating_sub(1));
            self.handoff_dirty = true;
        }
    }

    fn set_handoff_after_seq(&mut self, next: Option<u64>) {
        if self.handoff_after_seq != next {
            self.handoff_after_seq = next;
            self.handoff_dirty = true;
        }
    }

    /// 统一收尾本轮状态：清空审批/提问与回合记账字段，按结果结清或回滚交接，并切换会话状态。
    pub(super) fn finish_turn_state(
        &mut self,
        ok: bool,
        interrupted: bool,
    ) -> Option<FinishedTurn> {
        // 只有取得当前轮次的结束信号才可改变状态、结算耗时和发布结果。
        let turn_id = self.turn_id.take()?;
        self.turn_input_seq = None;
        self.pending.clear();
        if ok && !interrupted {
            // 异步轮次型提问（如 Codex `request_user_input_async`、Agy `ask_question`）在回合正常结束后仍保留待答。
            self.pending_questions.retain(|q| q.deferred);
        } else {
            self.pending_questions.clear();
        }
        let turn_progressed = std::mem::take(&mut self.turn_progressed);
        let mut reset_failed_handoff_driver = false;
        if let Some(handoff) = self.in_flight_handoff.take() {
            let keep_thread =
                ok || (interrupted && self.session.external_id.is_some() && turn_progressed);
            if keep_thread {
                self.set_handoff_after_seq(None);
            } else {
                let resumed = self.handoff_after_seq.is_some_and(|seq| seq > 0);
                self.pending_handoff = (!resumed).then_some(handoff);
                self.set_handoff_after_seq(Some(0));
                reset_failed_handoff_driver = self.session.external_id.is_some();
                self.session.external_id = None;
                self.session.context_used = None;
            }
        }
        self.dispatched = false;
        self.cold_launching = false;
        if std::mem::take(&mut self.reset_context_on_finish) {
            self.session.context_limit = 0;
        }
        let model_label = self
            .turn_model_label
            .take()
            .unwrap_or_else(|| engine::format_model_label(&self.session));
        let provider = self.turn_provider.take().unwrap_or(self.session.provider);
        let (duration_ms, wait_ms) = self.take_turn_timing();
        let hold_queue = self.hold_queue;
        self.hold_queue = false;
        self.session.status = if ok || interrupted {
            SessionStatus::Idle
        } else {
            SessionStatus::Error
        };
        // 非打断、未归档的顶层会话无论成功或出错均标为未读；附着子会话与被打断回合保持已读。
        self.session.unread =
            !interrupted && !self.session.archived && self.session.parent_id.is_none();
        let now = now_ms();
        self.session.updated_at = now;
        self.mark_active(now);
        let handoff_after_seq_update =
            std::mem::take(&mut self.handoff_dirty).then_some(self.handoff_after_seq);
        Some(FinishedTurn {
            session: self.session.clone(),
            turn_id,
            model_label,
            provider,
            duration_ms,
            wait_ms,
            hold_queue,
            reset_failed_handoff_driver,
            handoff_after_seq_update,
        })
    }

    /// 递增驱动代际并清理进程存活字段，返回被分离的驱动与需要对外广播的会话快照。
    fn take_driver(&mut self) -> (Option<Arc<dyn DriverSession>>, Option<Session>) {
        self.driver_gen = self.driver_gen.saturating_add(1);
        let was_alive = self.session.process_alive;
        self.session.process_alive = false;
        self.driver_started_at = None;
        self.applied_auto_compact = None;
        (self.driver.take(), was_alive.then(|| self.session.clone()))
    }

    /// 统一刷新活跃时间戳：单调时钟与墙钟同步推进，杜绝两套时钟分叉。
    pub(super) fn mark_active(&mut self, now: i64) {
        self.last_activity = Instant::now();
        self.last_active_at = now;
    }

    /// 计算当前已闲置时长：取单调时钟与墙钟差值的较大者，兼容 macOS 休眠期间单调时钟暂停。
    pub(super) fn idle_elapsed(&self, now: i64) -> Duration {
        let mono = self.last_activity.elapsed();
        let wall_ms = now.saturating_sub(self.last_active_at).max(0) as u64;
        mono.max(Duration::from_millis(wall_ms))
    }
}

pub(super) fn is_busy(status: SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::Running | SessionStatus::WaitingApproval
    )
}

impl LiveSession {
    pub(super) fn new(session: Session, handoff_after_seq: Option<u64>) -> Self {
        let last_active_at = session.updated_at;
        Self {
            inner: Mutex::new(LiveState {
                session,
                driver: None,
                queue: VecDeque::new(),
                system_queue: VecDeque::new(),
                promoted_next: None,
                pending: Vec::new(),
                pending_questions: Vec::new(),
                turn_id: None,
                dispatched: false,
                turn_input_seq: None,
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
                turn_progressed: false,
                cold_launching: false,
                mcp_dirty: false,
                applied_auto_compact: None,
                reset_context_on_finish: false,
                handoff_after_seq,
                handoff_dirty: false,
            }),
            action: Mutex::new(()),
            driver_init: Mutex::new(()),
        }
    }

    /// 预检本次发消息是否需要冷启动或重建驱动（调用方已持有 `self.action`）：
    /// - 驱动已热常驻且配置未脏 -> 返回 `Ok(false)` 走同步快路径；
    /// - 需要拉起/重建 -> 同步校验厂商与目录合法性、异步回收旧脏驱动，返回 `Ok(true)` 走秒回异步冷启动。
    pub(super) async fn prepare_cold_launch(&self, engine: &Engine) -> Result<bool, SessionError> {
        if engine.is_shutting_down() {
            return Err(SessionError::Provider(
                "Hub 正在停机，已拒绝启动新进程".into(),
            ));
        }
        let session = self.inner.lock().await.session.clone();
        let auto_compact = engine.resolved_auto_compact(&session).await;
        {
            let state = self.inner.lock().await;
            if state.driver.is_some()
                && !state.mcp_dirty
                && state.applied_auto_compact == auto_compact
            {
                return Ok(false);
            }
        }
        if engine.providers.get(session.provider).is_none() {
            return Err(SessionError::Provider(format!(
                "未注册厂商: {}",
                session.provider.as_str()
            )));
        }
        let _ = engine.resolve_working_dir(&session).await?;
        let stale = {
            let mut state = self.inner.lock().await;
            state.mcp_dirty = false;
            state
                .driver
                .is_some()
                .then(|| state.take_driver().0)
                .flatten()
        };
        if let Some(old_driver) = stale {
            tokio::spawn(stop_driver(old_driver));
        }
        Ok(true)
    }

    /// 懒加载或按 `external_id` 恢复底层驱动，并只启动一路事件泵（由 `driver_init` 互斥，不要求持有 `self.action`）。
    pub(super) fn ensure_driver<'a>(
        self: &'a Arc<Self>,
        engine: &'a Engine,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionError>> + Send + 'a>> {
        Box::pin(async move {
            let _init = self.driver_init.lock().await;
            if engine.is_shutting_down() {
                return Err(SessionError::Provider(
                    "Hub 正在停机，已拒绝启动新进程".into(),
                ));
            }
            let session = self.inner.lock().await.session.clone();
            let auto_compact = engine.resolved_auto_compact(&session).await;
            let (stale_driver, start_gen) = {
                let mut state = self.inner.lock().await;
                if state.session.archived {
                    return Err(SessionError::Archived);
                }
                let in_use = is_busy(state.session.status)
                    || !state.pending.is_empty()
                    || !state.pending_questions.is_empty();
                if state.driver.is_some()
                    && (in_use || (!state.mcp_dirty && state.applied_auto_compact == auto_compact))
                {
                    return Ok(());
                }
                state.mcp_dirty = false;
                let stale = state
                    .driver
                    .is_some()
                    .then(|| state.take_driver().0)
                    .flatten();
                (stale, state.driver_gen)
            };
            let had_stale = stale_driver.is_some();
            if let Some(old_driver) = stale_driver {
                tokio::spawn(stop_driver(old_driver));
            }
            let provider = engine.providers.get(session.provider).ok_or_else(|| {
                SessionError::Provider(format!("未注册厂商: {}", session.provider.as_str()))
            })?;
            let cwd = engine.resolve_working_dir(&session).await?;
            let mut mcp_servers = engine
                .store
                .list_external_mcps()
                .await
                .map_err(|err| SessionError::Storage(err.to_string()))?;
            if let Some(provider) = engine.extra_mcps.read().await.as_ref() {
                let extra = provider(&session);
                if !extra.is_empty() {
                    let reserved: std::collections::HashSet<String> = extra
                        .iter()
                        .map(|s| s.name.trim().to_ascii_lowercase())
                        .collect();
                    mcp_servers.retain(|s| !reserved.contains(&s.name.trim().to_ascii_lowercase()));
                    mcp_servers.extend(extra);
                }
            }
            let system_prompt =
                crate::sessions::prompt::build_system_prompt(&session, &mcp_servers);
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
            let (boxed, mut rx) = match provider.open(spec).await {
                Ok(pair) => pair,
                Err(err) => {
                    if had_stale {
                        let snapshot = self.inner.lock().await.session.clone();
                        let _ = engine::publish_session(engine, &snapshot).await;
                    }
                    return Err(provider_err(err));
                }
            };
            let driver: Arc<dyn DriverSession> = Arc::from(boxed);
            if session.external_id.is_some() {
                // 先确认原生续聊是否成功，再决定首条消息应带完整历史还是仅带离开期间的增量。
                if let Err(err) = driver.warm_up().await {
                    stop_driver(driver).await;
                    return Err(provider_err(err));
                }
                if launch_obsolete(&*self.inner.lock().await, &session, start_gen) {
                    stop_driver(driver).await;
                    return Err(SessionError::Provider(
                        "会话状态已变更，已取消旧驱动启动".into(),
                    ));
                }
                if let Err(err) = pump::apply_startup_events(engine, self, &mut rx).await {
                    stop_driver(driver).await;
                    return Err(err);
                }
            }
            let alive_now = driver.process_status().await.alive;
            let now = now_ms();
            let (generation, session_to_emit) = {
                let mut state = self.inner.lock().await;
                if engine.is_shutting_down() || launch_obsolete(&state, &session, start_gen) {
                    drop(state);
                    stop_driver(driver).await;
                    return Err(SessionError::Provider(
                        "会话状态已变更，已取消启动新进程".into(),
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
                state.applied_auto_compact = auto_compact;
                state.mark_active(now);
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
                let _ = engine::publish_session(engine, &session).await;
            }
            let engine = engine.clone();
            let live = Arc::clone(self);
            tokio::spawn(async move {
                pump::run_pump(rx, engine, live, generation).await;
            });
            Ok(())
        })
    }

    pub(super) async fn touch(&self) {
        let mut state = self.inner.lock().await;
        state.mark_active(now_ms());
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
            let active_queue = ((!state.queue.is_empty() && !state.hold_queue)
                || !state.system_queue.is_empty())
                && !state.session.archived;
            if state.driver.is_none()
                || is_busy(state.session.status)
                || active_queue
                || !state.pending.is_empty()
                || !state.pending_questions.is_empty()
            {
                return false;
            }
            if let Some(limit) = min_idle
                && state.idle_elapsed(now_ms()) < limit
            {
                return false;
            }
            state.take_driver()
        };
        if let Some(driver) = driver {
            stop_driver(driver).await;
            if let Some(session) = session_to_emit {
                let _ = engine::publish_session(engine, &session).await;
            }
            return true;
        }
        false
    }

    async fn detach_driver(&self, wait: bool) -> Option<Session> {
        let (driver, session_to_emit) = self.inner.lock().await.take_driver();
        if let Some(driver) = driver {
            if wait {
                stop_driver(driver).await;
            } else {
                tokio::spawn(stop_driver(driver));
            }
        }
        session_to_emit
    }

    pub(super) async fn force_stop(&self) -> Option<Session> {
        self.detach_driver(true).await
    }

    /// 立即分离旧驱动并在后台异步终止子进程，避免切换 Agent 阻塞等待旧 CLI 退出。
    pub(super) async fn detach_driver_async(&self) -> Option<Session> {
        self.detach_driver(false).await
    }

    /// 强制停止驱动，并在进程存活标记发生变化时对外广播最新会话状态。
    pub(super) async fn force_stop_and_emit(&self, engine: &Engine) {
        if let Some(session) = self.force_stop().await {
            let _ = engine::publish_session(engine, &session).await;
        }
    }
}

fn launch_obsolete(state: &LiveState, expected: &Session, start_gen: u64) -> bool {
    let s = &state.session;
    state.driver_gen != start_gen
        || s.archived
        || s.provider != expected.provider
        || s.model != expected.model
        || s.effort != expected.effort
        || s.fast != expected.fast
        || s.thinking != expected.thinking
        || s.context_tier != expected.context_tier
        || s.permission != expected.permission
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
    SessionError::Provider(err.to_string())
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
