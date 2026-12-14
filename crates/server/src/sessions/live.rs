//! 活跃会话内存态：驱动句柄、排队消息、待审批/提问列表与回合计时。

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mesh_protocol::{
    ApprovalRequest, ImageAttachment, ProviderKind, QuestionRequest, QueuedMessage, Session,
    SessionStatus, TurnKind,
};
use mesh_providers::{DriverSession, ProviderError, SessionLaunchSpec};
use tokio::sync::Mutex;

use crate::sessions::SessionError;
use crate::sessions::engine::{Engine, now_ms};
use crate::sessions::pump;
use crate::sessions::telemetry::ActiveTurn;

pub(super) type SessionSnapshot = (u64, Session);
/// 已从 `LiveState` 摘除、待回收的旧驱动，以及需要对外广播的 `process_alive=false` 快照。
type TakenDriver = (Option<Arc<dyn DriverSession>>, Option<SessionSnapshot>);

/// 进程内正在托管的会话。
pub(super) struct LiveSession {
    pub inner: Mutex<LiveState>,
    /// 最近已提交的快照版本；先取此锁再取全局发布锁，禁止持有 inner 时等待此锁。
    pub persist_gate: Mutex<u64>,
    /// 串行化发消息、打断、参数变更与轮次收尾，避免队列和状态交错。
    pub action: Mutex<()>,
    /// 串行化底层 CLI 驱动拉起与预热，不占 `action` 锁，确保冷启动期间打断与排队立即响应。
    pub driver_init: Mutex<()>,
}

pub(super) struct LiveState {
    pub session: Session,
    session_rev: u64,
    pub driver: Option<Arc<dyn DriverSession>>,
    pub queue: VecDeque<QueuedMessage>,
    /// 系统唤醒专用队列：不混入用户排队消息胶囊、出队保持 `TurnKind::System`，且不受手动打断 `hold_queue` 搁置。
    pub system_queue: VecDeque<String>,
    /// 忙时提升的单条排队消息，当前轮次收尾后优先启动。
    pub promoted_next: Option<QueuedMessage>,
    pub pending: Vec<ApprovalRequest>,
    pub pending_questions: Vec<QuestionRequest>,
    /// 当前回合的全部运行期状态；结束或回滚时整体 `take()` / 置空，不会残留零散字段。
    pub current_turn: Option<ActiveTurn>,
    /// 手动打断后持续搁置，直到主动发送、提升或清空用户队列。
    pub hold_queue: bool,
    pub(super) driver_gen: u64,
    /// 最近一次活跃时间（用于空闲超时休眠热进程）。
    pub last_activity: Instant,
    /// 最近一次活跃的 Unix 毫秒时间戳（供前端展示闲置时长）。
    pub last_active_at: i64,
    /// 当前常驻子进程的启动时间戳（Unix 毫秒）。
    pub driver_started_at: Option<i64>,
    /// 外部 MCP 或总控 MCP 挂载状态发生变化，空闲态下轮启动前自动无感重建热进程。
    pub mcp_dirty: bool,
    /// 当前存活驱动启动时实际传入的自动压缩参数，用于窗口确认或切模型后重建驱动。
    pub applied_auto_compact: Option<String>,
}

/// 单轮收尾结算结果（供正常结束、启动失败与驱动异常退出三条路径共享，避免状态遗漏）。
pub(super) struct FinishedTurn {
    pub session: Session,
    pub turn_id: String,
    pub model_label: String,
    pub provider: ProviderKind,
    pub duration_ms: u64,
    pub wait_ms: u64,
    pub rev: u64,
    pub emit_compact_boundary: bool,
}

impl LiveState {
    pub(super) fn advance_rev(&mut self) -> u64 {
        self.session_rev = self.session_rev.saturating_add(1);
        self.session_rev
    }

    /// 在修改会话的同一把 inner 锁内分配版本，不能按异步落盘的先后分配。
    pub(super) fn snapshot(&mut self) -> SessionSnapshot {
        (self.advance_rev(), self.session.clone())
    }

    pub(super) fn turn_id(&self) -> Option<&str> {
        self.current_turn.as_ref().map(|turn| turn.id.as_str())
    }

    pub(super) fn turn_kind(&self) -> Option<TurnKind> {
        self.current_turn.as_ref().map(|turn| turn.kind)
    }

    pub(super) fn dispatched(&self) -> bool {
        self.current_turn
            .as_ref()
            .is_some_and(|turn| turn.dispatched)
    }

    pub(super) fn cold_launching(&self) -> bool {
        self.current_turn
            .as_ref()
            .is_some_and(|turn| turn.cold_launching)
    }

    pub(super) fn mark_wait_start(&mut self) {
        if let Some(turn) = self.current_turn.as_mut() {
            turn.mark_wait_start();
        }
    }

    pub(super) fn flush_wait_if_clear(&mut self) {
        if self.pending.is_empty()
            && self.pending_questions.is_empty()
            && let Some(turn) = self.current_turn.as_mut()
        {
            turn.flush_wait();
        }
    }

    /// 统一收尾本轮状态：整体取走 `current_turn`，清空审批/提问并切换会话状态。
    pub(super) fn finish_turn_state(
        &mut self,
        ok: bool,
        interrupted: bool,
    ) -> Option<FinishedTurn> {
        let turn = self.current_turn.take()?;
        let done = ok && !interrupted;
        self.pending.clear();
        if done {
            // 异步轮次型提问（如 Codex `request_user_input_async`、Agy `ask_question`）在回合正常结束后仍保留待答。
            self.pending_questions.retain(|q| q.deferred);
        } else {
            self.pending_questions.clear();
        }
        if turn.reset_context_on_finish {
            self.session.context_limit = 0;
        }
        // 压缩未测得压缩后水位时旧高水位已失真：成功收尾，或被打断/失败但边界已落下，均须清空。
        let emit_compact_boundary = turn.compact.is_some_and(|compact| {
            if !compact.measured_post && (done || compact.boundary_emitted) {
                self.session.context_used = None;
            }
            done && !compact.boundary_emitted
        });
        let (model_label, provider, turn_id) =
            (turn.model_label.clone(), turn.provider, turn.id.clone());
        let (duration_ms, wait_ms) = turn.timing();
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
        let (rev, session) = self.snapshot();
        Some(FinishedTurn {
            session,
            turn_id,
            model_label,
            provider,
            duration_ms,
            wait_ms,
            rev,
            emit_compact_boundary,
        })
    }

    /// 测试辅助：不经落盘直接装入一个普通对话回合。
    #[cfg(test)]
    pub(super) fn begin_test_turn(&mut self, id: &str) {
        let turn = ActiveTurn::new(id.into(), TurnKind::Chat, &self.session, false, false);
        self.current_turn = Some(turn);
    }

    /// 驱动当前是否处于可安全休眠卸载的空闲态（无运行中回合、无待处理审批/提问、无活跃排队或系统队列）。
    pub(super) fn can_detach_driver(&self) -> bool {
        let active_queue = ((!self.queue.is_empty() && !self.hold_queue)
            || self.promoted_next.is_some()
            || !self.system_queue.is_empty())
            && !self.session.archived;
        !is_busy(self.session.status)
            && self.current_turn.is_none()
            && !active_queue
            && self.pending.is_empty()
            && self.pending_questions.is_empty()
    }

    /// 活跃会话是否完全空闲且无任何挂起状态，可安全从内存 `lives` 索引驱逐。
    pub(super) fn is_evictable(&self) -> bool {
        self.driver.is_none()
            && !is_busy(self.session.status)
            && self.current_turn.is_none()
            && self.queue.is_empty()
            && self.system_queue.is_empty()
            && self.promoted_next.is_none()
            && self.pending.is_empty()
            && self.pending_questions.is_empty()
    }

    /// 按消息 ID 从用户排队中移除并返回该条目。
    pub(super) fn take_queued(&mut self, queue_id: &str) -> Result<QueuedMessage, SessionError> {
        let pos = self
            .queue
            .iter()
            .position(|item| item.id == queue_id)
            .ok_or_else(|| SessionError::NotFound(queue_id.to_owned()))?;
        self.queue
            .remove(pos)
            .ok_or_else(|| SessionError::NotFound(queue_id.to_owned()))
    }

    fn driver_matches_config(&self, auto_compact: &Option<String>) -> bool {
        self.driver.is_some() && !self.mcp_dirty && &self.applied_auto_compact == auto_compact
    }

    /// 递增驱动代际并清理进程存活字段，返回被分离的驱动与需要对外广播的会话快照。
    fn take_driver(&mut self) -> TakenDriver {
        self.driver_gen = self.driver_gen.saturating_add(1);
        let was_alive = self.session.process_alive;
        self.session.process_alive = false;
        self.driver_started_at = None;
        self.mcp_dirty = false;
        self.applied_auto_compact = None;
        (self.driver.take(), was_alive.then(|| self.snapshot()))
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
                session_rev: 0,
                driver: None,
                queue: VecDeque::new(),
                system_queue: VecDeque::new(),
                promoted_next: None,
                pending: Vec::new(),
                pending_questions: Vec::new(),
                current_turn: None,
                hold_queue: false,
                driver_gen: 0,
                last_activity: Instant::now(),
                last_active_at,
                driver_started_at: None,
                mcp_dirty: false,
                applied_auto_compact: None,
            }),
            persist_gate: Mutex::new(0),
            action: Mutex::new(()),
            driver_init: Mutex::new(()),
        }
    }

    /// 预检本次发消息是否需要冷启动或重建驱动（调用方已持有 `self.action`）：
    /// - 驱动已热常驻且配置未脏 -> 返回 `Ok(false)` 走同步快路径；
    /// - 需要拉起/重建 -> 仅同步校验厂商与目录合法性并返回 `Ok(true)` 走秒回异步冷启动；旧脏驱动统一由 `ensure_driver` 退役。
    pub(super) async fn prepare_cold_launch(&self, engine: &Engine) -> Result<bool, SessionError> {
        if engine.is_shutting_down() {
            return Err(SessionError::Provider(
                "Hub 正在停机，已拒绝启动新进程".into(),
            ));
        }
        let session = self.inner.lock().await.session.clone();
        let auto_compact = engine.resolved_auto_compact(&session).await;
        if self.inner.lock().await.driver_matches_config(&auto_compact) {
            return Ok(false);
        }
        if engine.providers.get(session.provider).is_none() {
            return Err(SessionError::Provider(format!(
                "未注册厂商: {}",
                session.provider.as_str()
            )));
        }
        let _ = engine.resolve_working_dir(&session).await?;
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
            let (taken, start_gen) = {
                let mut state = self.inner.lock().await;
                if state.session.archived {
                    return Err(SessionError::Archived);
                }
                // 冷启动回合尚未投递给驱动，旧脏驱动不算在用，必须允许就地退役重建。
                let in_use = !state.cold_launching()
                    && (is_busy(state.session.status)
                        || !state.pending.is_empty()
                        || !state.pending_questions.is_empty());
                if state.driver_matches_config(&auto_compact) || (state.driver.is_some() && in_use)
                {
                    return Ok(());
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
            let (boxed, mut rx) = match provider.open(spec).await {
                Ok(pair) => pair,
                Err(err) => return Err(provider_err(err)),
            };
            let driver: Arc<dyn DriverSession> = Arc::from(boxed);
            if session.external_id.is_some() {
                // 先预热确认原生线程可恢复，并应用启动阶段事件（如底层 SessionReset）。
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
                    Some(state.snapshot())
                } else {
                    None
                };
                (generation, emit)
            };
            if let Some((rev, session)) = session_to_emit {
                let _ = self.persist_snapshot(engine, rev, &session, None).await;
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
        let taken = {
            let mut state = self.inner.lock().await;
            if state.driver.is_none() || !state.can_detach_driver() {
                return false;
            }
            if let Some(limit) = min_idle
                && state.idle_elapsed(now_ms()) < limit
            {
                return false;
            }
            state.take_driver()
        };
        self.retire_and_persist(engine, taken, true).await
    }

    /// 退役已摘除的驱动并立即持久化广播离线快照，返回是否真有驱动被回收。
    async fn retire_and_persist(&self, engine: &Engine, taken: TakenDriver, wait: bool) -> bool {
        let had_driver = taken.0.is_some();
        if let Some((rev, session)) = retire_driver(taken, wait).await {
            let _ = self.persist_snapshot(engine, rev, &session, None).await;
        }
        had_driver
    }

    async fn detach_driver(&self, wait: bool) -> Option<SessionSnapshot> {
        let taken = self.inner.lock().await.take_driver();
        retire_driver(taken, wait).await
    }

    pub(super) async fn force_stop(&self) -> Option<SessionSnapshot> {
        self.detach_driver(true).await
    }

    /// 立即分离旧驱动并在后台异步终止子进程，避免切换 Agent 阻塞等待旧 CLI 退出。
    pub(super) async fn detach_driver_async(&self) -> Option<SessionSnapshot> {
        self.detach_driver(false).await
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
    // 队列广播与详情都只需要图片元数据；不克隆大图，原始数据留给出队或撤回。
    queue
        .iter()
        .map(|msg| QueuedMessage {
            id: msg.id.clone(),
            text: msg.text.clone(),
            queued_at: msg.queued_at,
            images: msg
                .images
                .iter()
                .map(|image| ImageAttachment {
                    name: image.name.clone(),
                    mime_type: image.mime_type.clone(),
                    data_base64: String::new(),
                })
                .collect(),
        })
        .collect()
}

/// 所有摘除旧驱动入口的统一收尾：回收进程（`wait` 决定是否等待退出）并交还待广播的离线快照。
async fn retire_driver((driver, snapshot): TakenDriver, wait: bool) -> Option<SessionSnapshot> {
    if let Some(driver) = driver {
        if wait {
            stop_driver(driver).await;
        } else {
            tokio::spawn(stop_driver(driver));
        }
    }
    snapshot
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
