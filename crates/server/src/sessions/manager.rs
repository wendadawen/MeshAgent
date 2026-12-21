//! 统一会话引擎：生命周期、排队插话、审批、打断与事件广播。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use mesh_protocol::{
    ApprovalRequest, Event, EventEnvelope, ImageAttachment, ProviderKind, QuestionRequest,
    QueuedMessage, Session, SessionStats,
};
use mesh_providers::ProviderRegistry;
use tokio::sync::{Mutex, RwLock, broadcast};

use crate::sessions::SessionError;
use crate::sessions::collab::clean_delegated_models;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{LiveSession, is_busy};
use crate::sessions::queue_state::{QueueGate, queue_snapshot};
mod history;
use crate::sessions::turn::{TurnSpec, enqueue, launch_turn};
use crate::storage::SqliteStore;
use crate::workspace::keep_awake::{KeepAwake, KeepAwakeGuard};

pub use controls::SwitchAgentParams;

/// 默认空闲休眠分钟数（回收后下次发消息按 `external_id` 自动恢复）。
pub const DEFAULT_IDLE_MINUTES: u32 = 15;
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// 会话历史单页默认拉取事件上限，保证长会话首屏秒开，支持向前翻页补齐更早历史。
const DEFAULT_HISTORY_PAGE_LIMIT: u32 = 300;
const MAX_HISTORY_PAGE_LIMIT: u32 = 2000;
/// 首屏历史快照字节预算（2 MiB，兼顾移动端弱网首屏速度与多图/超宽工具输出场景）。
const HISTORY_PAGE_BYTES: usize = 2 * 1024 * 1024;

/// 会话详情：元数据、当前页历史事件、是否还有更早历史、内存队列与待处理审批/提问。
#[derive(Debug, Clone)]
pub struct SessionDetail {
    pub session: Session,
    pub events: Vec<EventEnvelope>,
    pub has_more: bool,
    pub queue: Vec<QueuedMessage>,
    pub queue_held: bool,
    pub pending_approvals: Vec<ApprovalRequest>,
    pub pending_questions: Vec<QuestionRequest>,
    pub stats: Option<SessionStats>,
}

/// 统一会话管理器。
pub struct SessionManager {
    pub(super) engine: Engine,
    pub(super) lives: Arc<Mutex<HashMap<String, Arc<LiveSession>>>>,
    pub(super) archive_locks: Mutex<HashMap<String, Weak<Mutex<()>>>>,
    idle_minutes: Arc<AtomicU32>,
    awake_sessions: Arc<StdMutex<HashMap<String, KeepAwakeGuard>>>,
    stats: history::StatsCache,
}

impl SessionManager {
    pub fn new(
        store: Arc<SqliteStore>,
        providers: Arc<ProviderRegistry>,
        data_dir: PathBuf,
    ) -> Self {
        let (events, _) = broadcast::channel(2048);
        let engine = Engine {
            store,
            providers,
            events,
            publish_lock: Arc::new(Mutex::new(())),
            shutting_down: Arc::new(AtomicBool::new(false)),
            auto_compact: Arc::new(RwLock::new(BTreeMap::new())),
            delegated_models: Arc::new(RwLock::new(None)),
            browser_mcp_enabled: Arc::new(AtomicBool::new(true)),
            extra_mcps: Arc::new(RwLock::new(None)),
            auto_approve_tool: Arc::new(RwLock::new(None)),
            data_dir,
        };
        let lives = Arc::new(Mutex::new(HashMap::new()));
        let idle_minutes = Arc::new(AtomicU32::new(DEFAULT_IDLE_MINUTES));
        let awake_sessions = Arc::new(StdMutex::new(HashMap::new()));
        spawn_idle_reaper(
            Arc::downgrade(&lives),
            engine.clone(),
            Arc::clone(&idle_minutes),
        );
        spawn_keep_awake_watcher(
            Arc::downgrade(&lives),
            engine.events.subscribe(),
            Arc::downgrade(&awake_sessions),
        );
        Self {
            engine,
            lives,
            archive_locks: Mutex::new(HashMap::new()),
            idle_minutes,
            awake_sessions,
            stats: history::StatsCache::default(),
        }
    }

    /// 返回指定会话当前存活 Agent CLI 主进程的 OS PID（供进程树观测器扫描子进程）。
    pub async fn agent_pid(&self, session_id: &str) -> Option<u32> {
        let live = self.lives.lock().await.get(session_id).cloned()?;
        let driver = live.inner.lock().await.driver.clone()?;
        let status = driver.process_status().await;
        status.alive.then_some(status.pid).flatten()
    }

    /// 调整空闲休眠阈值（分钟，0 表示不休眠），下一次巡检即生效。
    pub fn set_idle_minutes(&self, minutes: u32) {
        self.idle_minutes.store(minutes, Ordering::Relaxed);
    }

    /// 注入最新的各厂商自动压缩策略（下一次驱动拉起生效）。
    pub async fn set_auto_compact(&self, map: BTreeMap<ProviderKind, String>) {
        *self.engine.auto_compact.write().await = map;
    }

    /// 注入最新的全局派工授权清单（由网关设置层同步，避免协作热路径重复读库解析 JSON）。
    pub async fn set_delegated_models(&self, map: BTreeMap<ProviderKind, Vec<String>>) {
        *self.engine.delegated_models.write().await = Some(clean_delegated_models(map));
    }

    /// 同步是否默认挂载内置隔离浏览器 MCP（由网关设置层调用）。
    pub fn set_browser_mcp_enabled(&self, enabled: bool) {
        self.engine
            .browser_mcp_enabled
            .store(enabled, Ordering::Relaxed);
    }

    /// 解析并确保指定会话的工作区根目录存在（无项目会话与子会话共享主会话沙箱目录，全仓唯一真源）。
    pub async fn session_working_dir(&self, session_id: &str) -> Result<PathBuf, SessionError> {
        let session = self.get_session(session_id).await?;
        self.engine.resolve_working_dir(&session).await
    }

    /// 优雅关闭全部活跃会话的常驻子进程（先立停机屏障封锁新启动，再带上限超时回收全部已有子进程）。
    pub async fn shutdown_all(&self) {
        self.engine.shutting_down.store(true, Ordering::SeqCst);
        let snapshot: Vec<Arc<LiveSession>> = self.lives.lock().await.values().cloned().collect();
        if snapshot.is_empty() {
            return;
        }
        let mut tasks = tokio::task::JoinSet::new();
        for live in snapshot {
            tasks.spawn(async move {
                let _ = live.force_stop().await;
            });
        }
        let drained = tokio::time::timeout(Duration::from_secs(3), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
        if drained.is_err() {
            tracing::warn!("优雅关闭会话驱动超时（3 秒），剩余子进程交由进程树回收兜底");
        }
        crate::util::lock_unpoisoned(&self.awake_sessions).clear();
        KeepAwake::global().flush_if_idle();
    }

    /// 订阅全局带序号实时事件流。
    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.engine.events.subscribe()
    }

    /// 广播 Hub 级全局事件（`session_id = None`），用于多端实时同步控制面变更。
    pub async fn publish_global(&self, event: Event) -> Result<(), SessionError> {
        engine::publish(&self.engine, None, event).await?;
        Ok(())
    }

    pub async fn list_sessions(
        &self,
        include_archived: bool,
        query: Option<&str>,
    ) -> Result<Vec<Session>, SessionError> {
        let mut sessions = self
            .engine
            .store
            .list_sessions(include_archived, query)
            .await
            .map_err(engine::map_store)?;
        // 先克隆驻留会话句柄并释放全局 `lives` 锁，再逐个锁会话 `inner`，避免全局锁跨会话锁等待。
        let snapshot: HashMap<String, Arc<LiveSession>> = {
            let lives = self.lives.lock().await;
            sessions
                .iter()
                .filter_map(|s| {
                    lives
                        .get(&s.id)
                        .map(|live| (s.id.clone(), Arc::clone(live)))
                })
                .collect()
        };
        for session in &mut sessions {
            if let Some(live) = snapshot.get(&session.id) {
                *session = live.inner.lock().await.session.clone();
            }
        }
        self.engine.enrich_sessions(&mut sessions).await;
        Ok(sessions)
    }

    /// 只在活跃会话中保存待决请求。先释放全局表锁，再逐一读取快照，包含已结束轮次的异步提问。
    pub async fn list_pending(&self) -> (Vec<ApprovalRequest>, Vec<QuestionRequest>) {
        let lives: Vec<_> = self.lives.lock().await.values().cloned().collect();
        let mut approvals = Vec::new();
        let mut questions = Vec::new();
        for live in lives {
            let state = live.inner.lock().await;
            if !state.session.archived {
                approvals.extend_from_slice(&state.pending);
                questions.extend(
                    state
                        .pending_questions
                        .iter()
                        .filter(|q| !q.awaiting_parent)
                        .cloned(),
                );
            }
        }
        (approvals, questions)
    }

    pub async fn get_session_detail(
        &self,
        session_id: &str,
        limit: Option<u32>,
    ) -> Result<SessionDetail, SessionError> {
        let live = self.lives.lock().await.get(session_id).cloned();
        let (session, queue, queue_held, pending, pending_questions) = if let Some(live) = live {
            let state = live.inner.lock().await;
            (
                state.session.clone(),
                queue_snapshot(&state.queue),
                state.gate == QueueGate::Held && !state.queue.is_empty(),
                state.pending.clone(),
                state.pending_questions.clone(),
            )
        } else {
            let session = self.stored_session(session_id).await?;
            (session, Vec::new(), false, Vec::new(), Vec::new())
        };
        let (raw, has_more, stats) = self.history_page(&session.id, None, limit).await?;
        let session = self.engine.enrich(session).await;
        Ok(SessionDetail {
            session,
            events: raw,
            has_more,
            queue,
            queue_held,
            pending_approvals: pending,
            pending_questions,
            stats,
        })
    }

    pub async fn send_message(
        &self,
        session_id: &str,
        text: &str,
        images: Vec<ImageAttachment>,
        steer: bool,
    ) -> Result<(bool, Option<String>), SessionError> {
        let started_at = Instant::now();
        let text = text.trim();
        if text.is_empty() && images.is_empty() {
            return Err(SessionError::InvalidInput("消息不能为空".into()));
        }
        let images_count = images.len();
        let images_bytes: usize = images.iter().map(|img| img.data_base64.len()).sum();
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let lock_started = Instant::now();
        let _action = live.action.lock().await;
        let lock_wait_ms = lock_started.elapsed().as_millis() as u64;
        let (busy, is_top_level, deferred_ids) = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            let has_deferred = state.pending_questions.iter().any(|q| q.deferred);
            if has_deferred && state.session.provider == ProviderKind::Agy && !images.is_empty() {
                return Err(SessionError::InvalidInput(
                    "当前正在回答 Agy 的提问，仅支持纯文字回复，请移除图片后发送或直接点击上方选项卡片"
                        .into(),
                ));
            }
            let busy = is_busy(state.session.status);
            let is_top_level = state.session.parent_id.is_none();
            // 仅记录待解决的异步提问 ID；须待回合启动成功后才真正移除，启动失败不丢提问。
            let deferred_ids: Vec<String> = if !busy && has_deferred {
                state
                    .pending_questions
                    .iter()
                    .filter(|q| q.deferred)
                    .map(|q| q.id.clone())
                    .collect()
            } else {
                Vec::new()
            };
            (busy, is_top_level, deferred_ids)
        };
        let outcome = if busy {
            // 先解除暂停再插话/入队：消息一旦被接受就不能再因收尾失败返回伪失败，诱发前端重发。
            self.clear_auto_continue_paused(session_id, is_top_level)
                .await?;
            let steered = steer
                && crate::sessions::turn::try_steer(&self.engine, &live, text, &images).await?;
            let queue_id = if steered {
                None
            } else {
                Some(enqueue(&self.engine, &live, text.to_owned(), images).await?)
            };
            (queue_id.is_some(), queue_id)
        } else {
            let spec = TurnSpec::chat(text, images, is_top_level);
            launch_turn(&self.engine, &live, spec).await?;
            self.resolve_deferred_questions(&live, session_id, &deferred_ids, text)
                .await;
            (false, None)
        };
        tracing::debug!(
            session_id,
            busy,
            queued = outcome.0,
            lock_wait_ms,
            total_ms = started_at.elapsed().as_millis() as u64,
            images_count,
            images_bytes,
            "send_message 完成"
        );
        Ok(outcome)
    }

    /// 回合启动成功后，将本次文字回复视为对异步提问的人工作答：移除并广播 `QuestionResolved`。
    async fn resolve_deferred_questions(
        &self,
        live: &LiveSession,
        session_id: &str,
        question_ids: &[String],
        answer: &str,
    ) {
        if question_ids.is_empty() {
            return;
        }
        let resolved: Vec<String> = {
            let mut state = live.inner.lock().await;
            let mut removed = Vec::new();
            state.pending_questions.retain(|q| {
                let hit = q.deferred && question_ids.contains(&q.id);
                if hit {
                    removed.push(q.id.clone());
                }
                !hit
            });
            if !removed.is_empty() {
                crate::sessions::pump_decisions::sync_pending_summary(&mut state);
            }
            removed
        };
        for question_id in resolved {
            let event = Event::QuestionResolved {
                question_id: question_id.clone(),
                answer: answer.to_owned(),
                resolved_by: mesh_protocol::DecisionActor::Human,
            };
            if let Err(err) = engine::publish(&self.engine, Some(session_id), event).await {
                tracing::warn!(session_id, question_id, "广播提问已解决事件失败: {err}");
            }
        }
    }

    pub async fn cancel_queued_message(
        &self,
        session_id: &str,
        queue_id: &str,
    ) -> Result<QueuedMessage, SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        live.edit_queue(&self.engine, |state| {
            let removed = state.take_queued(queue_id)?;
            if state.queue.is_empty()
                && state.system_queue.is_empty()
                && state.gate == QueueGate::Held
            {
                state.gate = QueueGate::Open;
            }
            Ok(removed)
        })
        .await
    }

    /// 按给定顺序重排当前所有未归档顶层置顶会话，通过递减 `pinned_at` 持久化并跨端广播。
    pub async fn reorder_pinned_sessions(
        &self,
        session_ids: &[String],
    ) -> Result<Vec<Session>, SessionError> {
        let mut current = self
            .engine
            .store
            .list_sessions(false, None)
            .await
            .map_err(|e| SessionError::Storage(e.to_string()))?;
        current.retain(|s| s.parent_id.is_none() && !s.archived && s.pinned_at.is_some());
        current.sort_by(|a, b| b.pinned_at.cmp(&a.pinned_at).then_with(|| a.id.cmp(&b.id)));
        let pinned_set: HashSet<&str> = current.iter().map(|s| s.id.as_str()).collect();
        let mut ordered = Vec::with_capacity(current.len());
        let mut seen = HashSet::with_capacity(current.len());
        for id in session_ids {
            if pinned_set.contains(id.as_str()) && seen.insert(id.clone()) {
                ordered.push(id.clone());
            }
        }
        for s in &current {
            if seen.insert(s.id.clone()) {
                ordered.push(s.id.clone());
            }
        }
        let max_existing = current
            .iter()
            .filter_map(|s| s.pinned_at)
            .max()
            .unwrap_or(0);
        let top = now_ms().max(max_existing).max(ordered.len() as i64);
        let mut updated = Vec::with_capacity(ordered.len());
        for (idx, id) in ordered.iter().enumerate() {
            let target = top - (idx as i64);
            let live = self.live_for(id).await?;
            let (changed, rev, snapshot) = {
                let mut state = live.inner.lock().await;
                if state.session.archived || state.session.pinned_at.is_none() {
                    continue;
                }
                if state.session.pinned_at == Some(target) {
                    (false, 0, state.session.clone())
                } else {
                    state.session.pinned_at = Some(target);
                    let (r, snap) = state.snapshot();
                    (true, r, snap)
                }
            };
            if changed {
                live.persist_snapshot(&self.engine, rev, &snapshot, None)
                    .await?;
            }
            updated.push(self.engine.enrich(snapshot).await);
        }
        Ok(updated)
    }

    /// 扫描并休眠超过指定空闲时长的常驻驱动，运行中或待审批会话不会被回收。
    #[cfg(test)]
    pub(crate) async fn reap_idle_drivers(&self, min_idle: Duration) -> usize {
        sweep_idle(&self.lives, &self.engine, min_idle).await
    }
}

fn spawn_keep_awake_watcher(
    lives: Weak<Mutex<HashMap<String, Arc<LiveSession>>>>,
    mut rx: broadcast::Receiver<EventEnvelope>,
    awake_sessions: Weak<StdMutex<HashMap<String, KeepAwakeGuard>>>,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        loop {
            match rx.recv().await {
                Ok(env) => {
                    let Event::SessionUpdated { session } = env.event else {
                        continue;
                    };
                    let Some(map_arc) = awake_sessions.upgrade() else {
                        break;
                    };
                    let mut map = crate::util::lock_unpoisoned(&map_arc);
                    if !session.archived && is_busy(session.status) {
                        map.entry(session.id)
                            .or_insert_with(|| KeepAwake::global().acquire());
                    } else {
                        map.remove(&session.id);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let (Some(lives_arc), Some(map_arc)) =
                        (lives.upgrade(), awake_sessions.upgrade())
                    else {
                        break;
                    };
                    let snapshot: Vec<(String, Arc<LiveSession>)> = lives_arc
                        .lock()
                        .await
                        .iter()
                        .map(|(k, v)| (k.clone(), Arc::clone(v)))
                        .collect();
                    let mut active_ids = HashSet::new();
                    for (id, live) in snapshot {
                        let st = live.inner.lock().await;
                        if !st.session.archived && is_busy(st.session.status) {
                            active_ids.insert(id);
                        }
                    }
                    let mut map = crate::util::lock_unpoisoned(&map_arc);
                    map.retain(|id, _| active_ids.contains(id));
                    for id in active_ids {
                        map.entry(id)
                            .or_insert_with(|| KeepAwake::global().acquire());
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

fn spawn_idle_reaper(
    lives: Weak<Mutex<HashMap<String, Arc<LiveSession>>>>,
    engine: Engine,
    idle_minutes: Arc<AtomicU32>,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        let mut ticker = tokio::time::interval(IDLE_SWEEP_INTERVAL);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let Some(map) = lives.upgrade() else {
                break;
            };
            let minutes = idle_minutes.load(Ordering::Relaxed);
            if minutes == 0 {
                continue;
            }
            let reaped =
                sweep_idle(&map, &engine, Duration::from_secs(u64::from(minutes) * 60)).await;
            if reaped > 0 {
                tracing::info!("已空闲休眠 {reaped} 个常驻会话进程");
            }
        }
    });
}

pub(super) async fn sweep_idle(
    lives: &Mutex<HashMap<String, Arc<LiveSession>>>,
    engine: &Engine,
    min_idle: Duration,
) -> usize {
    let snapshot: Vec<(String, Arc<LiveSession>)> = lives
        .lock()
        .await
        .iter()
        .map(|(k, v)| (k.clone(), Arc::clone(v)))
        .collect();
    let mut reaped = 0;
    let mut evict_candidates = Vec::new();
    for (id, live) in snapshot {
        if live.detach_if_idle(engine, Some(min_idle)).await {
            reaped += 1;
        }
        if let Ok(state) = live.inner.try_lock()
            && state.is_evictable()
            && state.idle_elapsed(now_ms()) >= min_idle
        {
            evict_candidates.push(id);
        }
    }
    if !evict_candidates.is_empty() {
        let mut map = lives.lock().await;
        for id in evict_candidates {
            let can_evict = map.get(&id).is_some_and(|live| {
                Arc::strong_count(live) == 1
                    && live.action.try_lock().is_ok()
                    && live.inner.try_lock().is_ok_and(|st| st.is_evictable())
            });
            if can_evict {
                map.remove(&id);
            }
        }
    }
    reaped
}

mod controls;
mod queue_ops;

#[cfg(test)]
mod tests;
