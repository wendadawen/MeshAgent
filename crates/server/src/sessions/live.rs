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
}

pub(super) struct LiveState {
    pub session: Session,
    pub driver: Option<Arc<dyn DriverSession>>,
    pub queue: VecDeque<QueuedMessage>,
    /// 系统唤醒专用队列：不混入用户排队消息胶囊、出队保持 `TurnKind::System`，且不受手动打断 `hold_queue` 搁置。
    pub system_queue: VecDeque<String>,
    pub pending: Vec<ApprovalRequest>,
    pub(super) history: Option<super::history::PendingHistory>,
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
    /// 本轮正在随首条消息发送的交接文本：仅在本轮 `TurnFinished { ok: true }` 后结清，失败/打断则回滚。
    pub in_flight_handoff: Option<PendingHandoff>,
    /// 外部 MCP 或总控 MCP 挂载状态发生变化，空闲态下轮启动前自动无感重建热进程。
    pub mcp_dirty: bool,
    /// 当前存活驱动启动时实际传入的自动压缩参数，用于窗口确认或切模型后重建驱动。
    pub applied_auto_compact: Option<String>,
    /// 本轮执行中发生切模型/切档位，收尾时清零 `context_limit`，防旧模型尾包污染新模型。
    pub reset_context_on_finish: bool,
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
        if let Some(seq) = self.turn_input_seq {
            self.session
                .handoff_after_seq
                .get_or_insert(seq.saturating_sub(1));
        }
    }

    /// 统一收尾本轮状态：清空审批/提问与回合记账字段，按结果结清或回滚交接，并切换会话状态。
    pub(super) fn finish_turn_state(&mut self, ok: bool, interrupted: bool) -> FinishedTurn {
        self.turn_input_seq = None;
        self.pending.clear();
        self.history = None;
        if ok && !interrupted {
            // 异步轮次型提问（如 Codex `request_user_input_async`、Agy `ask_question`）在回合正常结束后仍保留待答。
            self.pending_questions.retain(|q| q.deferred);
        } else {
            self.pending_questions.clear();
        }
        let mut reset_failed_handoff_driver = false;
        if let Some(handoff) = self.in_flight_handoff.take() {
            if ok {
                self.session.handoff_after_seq = None;
            } else {
                let resumed = self.session.handoff_after_seq.is_some_and(|seq| seq > 0);
                self.pending_handoff = (!resumed).then_some(handoff);
                self.session.handoff_after_seq = Some(0);
                reset_failed_handoff_driver = self.session.external_id.is_some();
                self.session.external_id = None;
                self.session.context_used = None;
            }
        }
        self.dispatched = false;
        if std::mem::take(&mut self.reset_context_on_finish) {
            self.session.context_limit = 0;
        }
        let turn_id = self.turn_id.take().unwrap_or_else(|| "turn".to_owned());
        let model_label = self
            .turn_model_label
            .take()
            .unwrap_or_else(|| crate::sessions::turn::format_model_label(&self.session));
        let provider = self.turn_provider.take().unwrap_or(self.session.provider);
        let (duration_ms, wait_ms) = self.take_turn_timing();
        let hold_queue = self.hold_queue;
        self.hold_queue = false;
        self.session.status = if ok || interrupted {
            SessionStatus::Idle
        } else {
            SessionStatus::Error
        };
        if ok && !interrupted && !self.session.archived {
            self.session.unread = true;
        } else if !ok {
            self.session.unread = false;
        }
        let now = now_ms();
        self.session.updated_at = now;
        self.mark_active(now);
        FinishedTurn {
            session: self.session.clone(),
            turn_id,
            model_label,
            provider,
            duration_ms,
            wait_ms,
            hold_queue,
            reset_failed_handoff_driver,
        }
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
    pub(super) fn new(session: Session) -> Self {
        let last_active_at = session.updated_at;
        Self {
            inner: Mutex::new(LiveState {
                session,
                driver: None,
                queue: VecDeque::new(),
                system_queue: VecDeque::new(),
                pending: Vec::new(),
                history: None,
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
                mcp_dirty: false,
                applied_auto_compact: None,
                reset_context_on_finish: false,
            }),
            action: Mutex::new(()),
        }
    }

    /// 懒加载或按 `external_id` 恢复底层驱动，并只启动一路事件泵（调用方必须已持有 `self.action`）。
    pub(super) fn ensure_driver<'a>(
        self: &'a Arc<Self>,
        engine: &'a Engine,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionError>> + Send + 'a>> {
        Box::pin(async move {
            if engine
                .shutting_down
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(SessionError::Provider(
                    "Hub 正在停机，已拒绝启动新进程".into(),
                ));
            }
            let session = self.inner.lock().await.session.clone();
            let raw_auto_compact = engine
                .auto_compact
                .read()
                .await
                .get(&session.provider)
                .cloned();
            let auto_compact = mesh_providers::auto_compact::resolve_launch_auto_compact(
                session.provider,
                raw_auto_compact.as_deref(),
                session.context_limit,
            );
            let stale_driver = {
                let mut state = self.inner.lock().await;
                let auto_compact_dirty = state.applied_auto_compact != auto_compact;
                let in_use = is_busy(state.session.status)
                    || !state.pending.is_empty()
                    || !state.pending_questions.is_empty();
                if state.driver.is_some() && (in_use || (!state.mcp_dirty && !auto_compact_dirty)) {
                    return Ok(());
                }
                state.mcp_dirty = false;
                if state.driver.is_some() {
                    state.driver_gen = state.driver_gen.wrapping_add(1);
                    state.session.process_alive = false;
                    state.driver_started_at = None;
                    state.applied_auto_compact = None;
                    state.driver.take()
                } else {
                    None
                }
            };
            let had_stale = stale_driver.is_some();
            if let Some(old_driver) = stale_driver {
                stop_driver(old_driver).await;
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
            let spec = SessionLaunchSpec {
                scope: mesh_execution::SessionScope::new(&engine.data_dir, &session.id)
                    .map_err(|err| SessionError::Provider(err.to_string()))?,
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
                if let Err(err) = pump::apply_startup_events(engine, self, &mut rx).await {
                    stop_driver(driver).await;
                    return Err(err);
                }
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
            state.driver_gen = state.driver_gen.saturating_add(1);
            state.driver_started_at = None;
            state.applied_auto_compact = None;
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
                let _ = engine::publish_session(engine, &session).await;
            }
            return true;
        }
        false
    }

    pub(super) async fn force_stop(&self) -> Option<Session> {
        let (driver, session_to_emit) = {
            let mut state = self.inner.lock().await;
            state.driver_gen = state.driver_gen.saturating_add(1);
            state.history = None;
            state.pending.retain(|p| p.history != Some(true));
            let was_alive = state.session.process_alive;
            state.session.process_alive = false;
            state.driver_started_at = None;
            state.applied_auto_compact = None;
            let emit = was_alive.then(|| state.session.clone());
            (state.driver.take(), emit)
        };
        if let Some(driver) = driver {
            stop_driver(driver).await;
        }
        session_to_emit
    }

    /// 强制停止驱动，并在进程存活标记发生变化时对外广播最新会话状态。
    pub(super) async fn force_stop_and_emit(&self, engine: &Engine) {
        if let Some(session) = self.force_stop().await {
            let _ = engine::publish_session(engine, &session).await;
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
    SessionError::Provider(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_protocol::PermissionMode;

    fn sample_session() -> Session {
        Session {
            id: "s1".into(),
            title: "测试".into(),
            provider: ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: true,
            context_tier: None,
            agent_profiles: None,
            handoff_after_seq: None,
            permission: PermissionMode::Auto,
            cwd: Some("/tmp".into()),
            status: SessionStatus::Idle,
            created_at: 1_000,
            updated_at: 1_000,
            archived: false,
            unread: false,
            pinned_at: None,
            parent_id: None,
            worktree_base_branch: None,
            roster_row_id: None,
            roster: mesh_protocol::SessionRoster::default(),
            external_id: None,
            context_used: None,
            context_limit: 0,
            process_alive: true,
            worktree_branch: None,
        }
    }

    #[test]
    fn mark_active_and_idle_elapsed_cover_wall_clock_advance() {
        let live = LiveSession::new(sample_session());
        let mut state = live.inner.blocking_lock();
        state.mark_active(10_000);
        assert_eq!(state.last_active_at, 10_000);
        // 模拟 macOS 休眠唤醒：单调时钟几乎未走，但墙钟已推进 20 分钟。
        let after_sleep = 10_000 + 20 * 60 * 1_000;
        assert!(state.idle_elapsed(after_sleep) >= Duration::from_secs(20 * 60));
        // 若系统时间回调，不产生负值，仍按单调时钟保底。
        assert!(state.idle_elapsed(5_000) < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn wake_while_busy_defers_auto_compact_rebuild_until_idle()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::sessions::SessionManager;
        use crate::storage::{SqliteStore, Store};
        use std::collections::BTreeMap;
        let root = std::env::temp_dir().join(format!("mesh-live-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await?;
        let store = Arc::new(SqliteStore::open_in_memory().await?);
        let mut s = sample_session();
        s.cwd = None;
        store.save_session(&s).await?;
        let mut reg = mesh_providers::ProviderRegistry::new();
        reg.register(Arc::new(mesh_providers::MockDriver::new()));
        let manager = SessionManager::new(store, Arc::new(reg), root.clone());
        manager.wake_session(&s.id).await?;
        let live = manager.live_for(&s.id).await?;
        let first = {
            let mut st = live.inner.lock().await;
            assert_eq!(st.driver_gen, 1);
            assert_eq!(st.applied_auto_compact, None);
            st.session.status = SessionStatus::Running;
            st.driver.clone().ok_or("缺少已启动驱动")?
        };
        // 忙中压缩参数变化（如首轮上报窗口改变换算结果）：重复 wake 不得重建并中断当前驱动。
        let cfg = BTreeMap::from([(ProviderKind::Mock, "85%".into())]);
        manager.set_auto_compact(cfg).await;
        manager.wake_session(&s.id).await?;
        {
            let mut st = live.inner.lock().await;
            assert_eq!(st.driver_gen, 1);
            assert_eq!(st.applied_auto_compact, None);
            let cur = st.driver.as_ref().ok_or("驱动被意外卸载")?;
            assert!(Arc::ptr_eq(&first, cur));
            st.session.status = SessionStatus::Idle;
        }
        // 回到空闲后再次唤醒，延迟生效并重建为新压缩参数。
        manager.wake_session(&s.id).await?;
        let st = live.inner.lock().await;
        assert_eq!(st.driver_gen, 3);
        assert!(!Arc::ptr_eq(
            &first,
            st.driver.as_ref().ok_or("驱动未重建")?
        ));
        assert_eq!(st.applied_auto_compact.as_deref(), Some("85%"));
        drop(st);
        manager.shutdown_all().await;
        let _ = tokio::fs::remove_dir_all(&root).await;
        Ok(())
    }
}
