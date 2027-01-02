//! 统一会话引擎：生命周期、排队插话、审批、打断与事件广播。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use mesh_protocol::{
    ApprovalRequest, Event, EventEnvelope, ImageAttachment, ProviderKind, QuestionRequest,
    QueuedMessage, Session, SessionStats,
};
use mesh_providers::ProviderRegistry;
use tokio::sync::{Mutex, RwLock, broadcast, watch};
use tokio::task::JoinHandle;

use crate::sessions::SessionError;
use crate::sessions::collab::clean_delegated_models;
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::{LiveSession, is_busy};
use crate::sessions::queue_state::{
    QueueGate, check_agy_deferred_images, check_message_text_bytes, check_queue_enqueue_budget,
    validate_base64_non_empty,
};
mod history;
use crate::sessions::turn::{TurnSpec, enqueue, launch_turn, settle_after_turn};
use crate::storage::SqliteStore;
use crate::util::now_ms;
use crate::workspace::keep_awake::{KeepAwake, KeepAwakeGuard};

pub use switch::SwitchAgentParams;

/// 默认空闲休眠分钟数（回收后下次发消息按 `external_id` 自动恢复）。
pub const DEFAULT_IDLE_MINUTES: u32 = 15;
/// 会话历史单页默认拉取事件上限，保证长会话首屏秒开，支持向前翻页补齐更早历史。
const DEFAULT_HISTORY_PAGE_LIMIT: u32 = 300;
const MAX_HISTORY_PAGE_LIMIT: u32 = 2000;
/// 首屏历史快照字节预算（2 MiB，兼顾移动端弱网首屏速度与多图/超宽工具输出场景）。
const HISTORY_PAGE_BYTES: usize = 2 * 1024 * 1024;
/// 单条消息最多允许携带的图片附件数。
const MAX_IMAGES_PER_MESSAGE: usize = 16;
/// 图片总量为传输帧中的文本转义和其他字段留出余量。
pub(crate) const MAX_MESSAGE_IMAGES_BASE64_BYTES: usize = 16 * 1024 * 1024;

/// 校验并规整用户提交的图片附件列表，封堵空图绕过、伪造内部引用、非法 MIME、折行 Base64 与文件名穿越。
pub(crate) fn validate_message_images(
    images: &mut [ImageAttachment],
) -> Result<usize, SessionError> {
    if images.len() > MAX_IMAGES_PER_MESSAGE {
        return Err(SessionError::InvalidInput(format!(
            "单条消息最多支持 {MAX_IMAGES_PER_MESSAGE} 张图片"
        )));
    }
    let mut total_bytes = 0usize;
    for img in images {
        let name = img.name.trim();
        if img.name.len() > 255 * 4 + 64
            || name.chars().count() > 255
            || name.contains("..")
            || name == "."
            || name.contains('/')
            || name.contains('\\')
            || img
                .name
                .chars()
                .any(crate::sessions::records::is_unsafe_display_char)
        {
            return Err(SessionError::InvalidInput("图片文件名无效".into()));
        }
        let mime = img.mime_type.trim().to_ascii_lowercase();
        if img.mime_type.len() > 64
            || mime.chars().any(char::is_control)
            || !matches!(
                mime.as_str(),
                "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif"
            )
        {
            return Err(SessionError::InvalidInput("不支持的图片 MIME 类型".into()));
        }
        img.name = name.to_owned();
        if img.data_base64.len() > MAX_MESSAGE_IMAGES_BASE64_BYTES + 64 {
            return Err(SessionError::InvalidInput("图片大小超出上限".into()));
        }
        let data = img.data_base64.trim();
        total_bytes = total_bytes.saturating_add(data.len());
        if total_bytes > MAX_MESSAGE_IMAGES_BASE64_BYTES {
            return Err(SessionError::InvalidInput(
                "消息图片总大小超出传输上限".into(),
            ));
        }
        validate_base64_non_empty(data)?;
        if data.len() != img.data_base64.len() {
            img.data_base64 = data.to_owned();
        }
        img.mime_type = mime;
    }
    Ok(total_bytes)
}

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
    pub(super) archive_locks: crate::util::KeyedLocks,
    /// 跨会话置顶与重排串行锁，防止并发 `reorder_pinned_sessions` / `pin_session` 写出重复 `pinned_at` 或混合脏序。
    pub(super) reorder_pin_lock: Mutex<()>,
    /// 父会话并发派工占位表（`parent_id -> 正在预热的 child_id 集合`），防止并发派工击穿 `MAX_RUNNING_CHILDREN`。
    pub(super) dispatch_slots: Arc<StdMutex<HashMap<String, HashSet<String>>>>,
    /// 仅在检查 `running_child_ids ∪ dispatch_slots` 并占位瞬间持有，不跨驱动启动等待。
    pub(super) dispatch_slot_locks: crate::util::KeyedLocks,
    idle_minutes: Arc<AtomicU32>,
    max_running_children: AtomicU32,
    awake_sessions: Arc<StdMutex<HashMap<String, KeepAwakeGuard>>>,
    bg_stop: watch::Sender<bool>,
    bg_tasks: StdMutex<Vec<JoinHandle<()>>>,
    stats: history::StatsCache,
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        self.engine.shutting_down.store(true, Ordering::SeqCst);
        let _ = self.bg_stop.send(true);
    }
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
            claude_cache_ttl: Arc::new(RwLock::new(mesh_protocol::ClaudeCacheTtlConfig::default())),
            delegated_models: Arc::new(RwLock::new(None)),
            delegation_probe_cache: Arc::new(RwLock::new(
                crate::sessions::engine::DelegationProbeCache::default(),
            )),
            browser_mcp_enabled: Arc::new(AtomicBool::new(true)),
            extra_mcps: Arc::new(RwLock::new(None)),
            auto_approve_tool: Arc::new(RwLock::new(None)),
            background: Default::default(),
            idle_exempt: Arc::new(RwLock::new(None)),
            data_dir,
        };
        let lives = Arc::new(Mutex::new(HashMap::new()));
        let dispatch_slots = Arc::new(StdMutex::new(HashMap::new()));
        let idle_minutes = Arc::new(AtomicU32::new(DEFAULT_IDLE_MINUTES));
        let awake_sessions = Arc::new(StdMutex::new(HashMap::new()));
        let (bg_stop, bg_stop_rx) = watch::channel(false);
        let mut bg_tasks = Vec::with_capacity(2);
        if let Some(handle) = background::spawn_idle_reaper(
            Arc::downgrade(&lives),
            Arc::downgrade(&dispatch_slots),
            engine.clone(),
            Arc::clone(&idle_minutes),
            bg_stop_rx.clone(),
        ) {
            bg_tasks.push(handle);
        }
        if let Some(handle) = background::spawn_keep_awake_watcher(
            Arc::downgrade(&lives),
            engine.events.subscribe(),
            Arc::downgrade(&awake_sessions),
            Arc::clone(&engine.shutting_down),
            bg_stop_rx,
        ) {
            bg_tasks.push(handle);
        }
        Self {
            engine,
            lives,
            archive_locks: crate::util::KeyedLocks::default(),
            reorder_pin_lock: Mutex::new(()),
            dispatch_slots,
            dispatch_slot_locks: crate::util::KeyedLocks::default(),
            idle_minutes,
            max_running_children: AtomicU32::new(mesh_protocol::DEFAULT_MAX_RUNNING_CHILDREN),
            awake_sessions,
            bg_stop,
            bg_tasks: StdMutex::new(bg_tasks),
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

    /// 调整单会话同时运行（含等待审批）的子代理上限（钳位至 1..=256），下次派工即生效。
    pub fn set_max_running_children(&self, limit: u32) {
        let clamped = limit.clamp(1, mesh_protocol::MAX_RUNNING_CHILDREN_LIMIT);
        self.max_running_children.store(clamped, Ordering::Relaxed);
    }

    /// 读取当前生效的单会话同时运行子代理上限。
    pub fn max_running_children(&self) -> usize {
        self.max_running_children.load(Ordering::Relaxed) as usize
    }

    /// 注入最新的各厂商自动压缩策略（下一次驱动拉起生效）。
    pub async fn set_auto_compact(&self, map: BTreeMap<ProviderKind, String>) {
        *self.engine.auto_compact.write().await = map;
    }

    /// 注入最新的 Claude Code Prompt Cache TTL 策略（下一次驱动拉起生效）。
    pub async fn set_claude_cache_ttl(&self, cfg: mesh_protocol::ClaudeCacheTtlConfig) {
        *self.engine.claude_cache_ttl.write().await = cfg;
    }

    /// 注入最新的全局派工授权清单（由网关设置层同步，避免协作热路径重复读库解析 JSON）。
    pub async fn set_delegated_models(&self, map: BTreeMap<ProviderKind, Vec<String>>) {
        *self.engine.delegated_models.write().await = Some(clean_delegated_models(map));
        self.engine.delegation_probe_cache.write().await.clear();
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

    /// 优雅关闭全部活跃会话的常驻子进程（先立停机屏障封锁新启动，再带上限超时回收全部已有子进程与后台守护协程）。
    pub async fn shutdown_all(&self) {
        self.engine.shutting_down.store(true, Ordering::SeqCst);
        let _ = self.bg_stop.send(true);
        let snapshot: Vec<Arc<LiveSession>> = self.lives.lock().await.values().cloned().collect();
        if !snapshot.is_empty() {
            let mut tasks = tokio::task::JoinSet::new();
            for live in snapshot {
                live.draining.send_replace(true);
                let engine = self.engine.clone();
                tasks.spawn(async move {
                    live.graceful_stop_for_shutdown(&engine).await;
                });
            }
            let drained = tokio::time::timeout(Duration::from_secs(3), async {
                while tasks.join_next().await.is_some() {}
            })
            .await;
            if drained.is_err() {
                tracing::warn!("优雅关闭会话驱动超时（3 秒），剩余子进程交由进程树回收兜底");
            }
        }
        crate::util::lock_unpoisoned(&self.awake_sessions).clear();
        KeepAwake::global().flush_if_idle();
        let bg_handles: Vec<JoinHandle<()>> =
            std::mem::take(&mut *crate::util::lock_unpoisoned(&self.bg_tasks));
        for mut handle in bg_handles {
            if tokio::time::timeout(Duration::from_secs(1), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
            }
        }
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

    /// 用内存活跃态覆盖一批已落盘会话快照（先释放全局 `lives` 锁再逐一读叶子 `inner` 锁）。
    pub(in crate::sessions) async fn overlay_live_sessions(&self, sessions: &mut [Session]) {
        let live_refs: Vec<Option<Arc<LiveSession>>> = {
            let lives = self.lives.lock().await;
            sessions.iter().map(|s| lives.get(&s.id).cloned()).collect()
        };
        for (session, live) in sessions.iter_mut().zip(live_refs) {
            if let Some(live) = live {
                *session = live.inner.lock().await.session.clone();
            }
        }
    }

    pub async fn list_sessions(
        &self,
        include_archived: bool,
    ) -> Result<Vec<Session>, SessionError> {
        let mut sessions = self
            .engine
            .store
            .list_sessions(include_archived)
            .await
            .map_err(engine::map_store)?;
        let mut pending = HashMap::new();
        for q in self
            .engine
            .store
            .deferred_questions(None, false)
            .await
            .map_err(engine::map_store)?
        {
            if !q.awaiting_parent {
                pending.entry(q.session_id.clone()).or_insert(q);
            }
        }
        for session in &mut sessions {
            if let Some(q) = pending.get(&session.id) {
                session.pending_summary =
                    crate::sessions::pump::compute_pending_summary(&[], std::slice::from_ref(q));
            }
        }
        self.overlay_live_sessions(&mut sessions).await;
        self.engine.enrich_sessions(&mut sessions).await;
        Ok(sessions)
    }

    /// 查询全部待决审批与提问（先扫内存活跃态，再补扫重启后尚未加载到内存的冷会话持久化 `deferred` 提问）。
    pub async fn list_pending(
        &self,
    ) -> (
        Vec<ApprovalRequest>,
        Vec<QuestionRequest>,
        HashMap<String, String>,
    ) {
        let lives: Vec<_> = self.lives.lock().await.values().cloned().collect();
        let mut approvals = Vec::new();
        let mut active_turns = HashMap::new();
        let mut questions = Vec::new();
        let mut seen_ids = HashSet::with_capacity(lives.len());
        for live in lives {
            let state = live.inner.lock().await;
            seen_ids.insert(state.session.id.clone());
            if !state.session.archived {
                if let Some(turn) = &state.current_turn
                    && (!state.pending.is_empty()
                        || state
                            .pending_questions
                            .iter()
                            .any(|q| !q.deferred && !q.awaiting_parent))
                {
                    active_turns.insert(state.session.id.clone(), turn.id.clone());
                }
                approvals.extend_from_slice(&state.pending);
                questions.extend(
                    state
                        .pending_questions
                        .iter()
                        .filter(|q| {
                            !q.awaiting_parent
                                && !(q.deferred
                                    && state.in_flight_deferred_answers.contains_key(&q.id))
                        })
                        .cloned(),
                );
            }
        }
        match self.engine.store.deferred_questions(None, false).await {
            Ok(cold) => questions.extend(
                cold.into_iter()
                    .filter(|q| !seen_ids.contains(&q.session_id) && !q.awaiting_parent),
            ),
            Err(err) => tracing::warn!("加载未驻留会话待答问题失败：{err}"),
        }
        (approvals, questions, active_turns)
    }

    pub async fn get_session_detail(
        &self,
        session_id: &str,
        limit: Option<u32>,
    ) -> Result<SessionDetail, SessionError> {
        crate::sessions::records::validate_session_id(session_id)?;
        let live = self.live_for(session_id).await?;
        let (raw, has_more, stats) = self.history_page(session_id, None, limit).await?;
        let tail = stats.as_ref().map_or(0, |stats| stats.as_of_seq);
        let (queue, queue_held) = self.queue_at(session_id, &raw, tail).await?;
        let (session, pending, pending_questions) = {
            let state = live.inner.lock().await;
            (
                state.session.clone(),
                state.pending.clone(),
                state
                    .pending_questions
                    .iter()
                    .filter(|q| !state.in_flight_deferred_answers.contains_key(&q.id))
                    .cloned()
                    .collect(),
            )
        };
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
        let target = if steer {
            self.observed_turn(session_id).await?
        } else {
            None
        };
        self.send_observed(session_id, text, images, steer, target.as_deref())
            .await
    }

    pub(crate) async fn send_observed(
        &self,
        session_id: &str,
        text: &str,
        mut images: Vec<ImageAttachment>,
        mut steer: bool,
        mut expected: Option<&str>,
    ) -> Result<(bool, Option<String>), SessionError> {
        let started_at = Instant::now();
        check_message_text_bytes(text)?;
        let text = text.trim();
        if text.is_empty() && images.is_empty() {
            return Err(SessionError::InvalidInput("消息不能为空".into()));
        }
        let images_bytes = validate_message_images(&mut images)?;
        let images_count = images.len();
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let lock_started = Instant::now();
        let _action = live.action.lock().await;
        let lock_wait_ms = lock_started.elapsed().as_millis() as u64;
        // 等待自动继续时发消息以用户为准（带轮次的非插话请求是重试，仍按忙碌拒绝）。
        if steer || expected.is_none() {
            {
                // 注定被拒的消息不取消自动继续。
                let state = live.inner.lock().await;
                if state.waiting_resume() {
                    check_agy_deferred_images(&state, &images)?;
                    check_queue_enqueue_budget(&state.queue, text.len(), images_bytes)?;
                }
            }
            if crate::sessions::resume::end_wait(&self.engine, &live).await? {
                steer = false;
                expected = None;
            }
        }
        let (busy, is_top_level, current_pinned_at) = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if steer && (expected.is_none() || expected != state.turn_id()) {
                return Err(SessionError::InvalidInput(
                    "当前轮次已结束，插话未发送".into(),
                ));
            }
            if !steer && expected.is_some() && is_busy(state.session.status) {
                return Err(SessionError::Busy);
            }
            check_agy_deferred_images(&state, &images)?;
            let busy = is_busy(state.session.status);
            if busy {
                check_queue_enqueue_budget(&state.queue, text.len(), images_bytes)?;
            }
            // 停掉等待后仍有排队消息时排到队尾，保持原顺序。
            let behind_queue = !busy && state.gate == QueueGate::Open && !state.queue.is_empty();
            (
                busy || behind_queue,
                state.session.parent_id.is_none(),
                state.session.pinned_at,
            )
        };
        let _pin_guard = if current_pinned_at.is_some() {
            Some(self.reorder_pin_lock.lock().await)
        } else {
            None
        };
        let send_now = now_ms();
        let bumped_pinned_at = if is_top_level {
            self.resolve_user_message_pinned_at(session_id, current_pinned_at, send_now)
                .await
        } else {
            None
        };
        let outcome = if busy {
            // 先解除暂停再插话/入队：消息一旦被接受就不能再因收尾失败返回伪失败，诱发前端重发。
            self.clear_auto_continue_paused(session_id, is_top_level)
                .await?;
            let steered = if steer {
                match crate::sessions::turn::try_steer(
                    &self.engine,
                    &live,
                    text,
                    &images,
                    crate::sessions::turn::DeferredSteer::Ignore,
                )
                .await?
                {
                    crate::sessions::turn::SteerOutcome::Steered => true,
                    crate::sessions::turn::SteerOutcome::NotSteered => false,
                    crate::sessions::turn::SteerOutcome::SteeredPersistFailed(err) => {
                        return Err(err);
                    }
                }
            } else {
                false
            };
            let queue_id = if steered {
                None
            } else {
                Some(enqueue(&self.engine, &live, text.to_owned(), images).await?)
            };
            self.record_busy_user_message_ts(&live, bumped_pinned_at, send_now)
                .await;
            if !is_busy(live.inner.lock().await.session.status)
                && let Err(err) = settle_after_turn(&self.engine, &live).await
            {
                // 消息已入队，启动失败由队列层搁置，不返回伪失败。
                tracing::warn!("自动继续取消后处理队列失败: {err}");
            }
            (queue_id.is_some(), queue_id)
        } else {
            let mut spec =
                TurnSpec::chat(text, images, is_top_level).with_user_message_bump(bumped_pinned_at);
            if let Some(id) = expected {
                self.validate_retry(session_id, id).await?;
                spec.retry_of = Some(id.to_owned());
            }
            // 空闲会话仅有一道待答题时，允许直接输入回复，目标在接收时冻结。
            if !text.is_empty() && !text.starts_with('/') {
                let state = live.inner.lock().await;
                let mut targets = state.pending_questions.iter().filter(|q| {
                    q.deferred && !state.in_flight_deferred_answers.contains_key(&q.id)
                });
                if let (Some(q), None) = (targets.next(), targets.next()) {
                    spec = spec.with_answering_question(&q.id);
                }
            }
            launch_turn(&self.engine, &live, spec).await?;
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

    /// 与轮次落盘共用发布锁。后台命令同时封口成功后，正在等锁的轮次也不能再提交。
    pub(crate) async fn stop_if_idle(&self, commit: impl FnOnce() -> bool) -> bool {
        let _publish = self.engine.publish_lock.lock().await;
        if self.engine.is_shutting_down() || self.active_session_count().await != 0 || !commit() {
            return false;
        }
        self.engine.shutting_down.store(true, Ordering::SeqCst);
        true
    }

    /// 扫描并休眠超过指定空闲时长的常驻驱动，运行中、待审批或等待子代理/后台任务的会话不会被回收。
    #[cfg(test)]
    pub(crate) async fn reap_idle_drivers(&self, min_idle: Duration) -> usize {
        background::sweep_idle(&self.lives, &self.dispatch_slots, &self.engine, min_idle).await
    }
}

mod background;
mod controls;
mod queue_ops;
mod switch;
mod switch_helpers;

#[cfg(test)]
mod tests;
