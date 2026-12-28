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
    QueueGate, check_message_text_bytes, check_queue_text_budget, queue_snapshot,
};
mod history;
use crate::sessions::turn::{TurnSpec, enqueue, launch_turn};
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
/// 单张图片 Base64 最大字节数（16 MiB）。
const MAX_SINGLE_IMAGE_BASE64_BYTES: usize = 16 * 1024 * 1024;
/// 单条消息所有图片 Base64 总字节上限（24 MiB，对齐出站 `FRAME_BUDGET = 32 MiB - 64 KiB`）。
const MAX_TOTAL_IMAGES_BASE64_BYTES: usize = 24 * 1024 * 1024;
/// 内部外置附件引用前缀，严禁客户端伪造传入。
const FORGED_BLOB_REF_PREFIX: &str = "mesh-blob:sha256:";

/// 校验并规整用户提交的图片附件列表，封堵空图绕过、伪造内部引用、非法 MIME、折行 Base64 与文件名穿越。
fn validate_message_images(images: &mut [ImageAttachment]) -> Result<usize, SessionError> {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    if images.len() > MAX_IMAGES_PER_MESSAGE {
        return Err(SessionError::InvalidInput(format!(
            "单条消息最多支持 {MAX_IMAGES_PER_MESSAGE} 张图片"
        )));
    }
    let mut total_bytes = 0usize;
    for img in images {
        let name = img.name.trim();
        if name.chars().count() > 255
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name
                .chars()
                .any(crate::sessions::records::is_unsafe_display_char)
        {
            return Err(SessionError::InvalidInput("图片文件名无效".into()));
        }
        let mime = img.mime_type.trim().to_ascii_lowercase();
        if mime.is_empty()
            || mime.len() > 128
            || mime.chars().any(char::is_control)
            || !matches!(
                mime.as_str(),
                "image/png"
                    | "image/jpeg"
                    | "image/jpg"
                    | "image/webp"
                    | "image/gif"
                    | "image/bmp"
                    | "image/tiff"
                    | "image/heic"
                    | "image/heif"
                    | "image/avif"
            )
        {
            return Err(SessionError::InvalidInput("不支持的图片 MIME 类型".into()));
        }
        if img
            .data_base64
            .trim_start()
            .starts_with(FORGED_BLOB_REF_PREFIX)
        {
            return Err(SessionError::InvalidInput(
                "图片数据包含非法内部引用前缀".into(),
            ));
        }
        if img.data_base64.is_empty() {
            return Err(SessionError::InvalidInput("图片数据不能为空".into()));
        }
        if img.data_base64.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err(SessionError::InvalidInput(
                "图片 Base64 数据不能包含空白或换行".into(),
            ));
        }
        if img.data_base64.len() > MAX_SINGLE_IMAGE_BASE64_BYTES {
            return Err(SessionError::InvalidInput("单张图片大小超出上限".into()));
        }
        let decoded = STANDARD
            .decode(&img.data_base64)
            .map_err(|_| SessionError::InvalidInput("图片 Base64 数据无效".into()))?;
        if decoded.is_empty() {
            return Err(SessionError::InvalidInput("图片数据不能为空".into()));
        }
        total_bytes = total_bytes.saturating_add(img.data_base64.len());
        if total_bytes > MAX_TOTAL_IMAGES_BASE64_BYTES {
            return Err(SessionError::InvalidInput(
                "消息图片总大小超出传输上限".into(),
            ));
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
            delegated_models: Arc::new(RwLock::new(None)),
            browser_mcp_enabled: Arc::new(AtomicBool::new(true)),
            extra_mcps: Arc::new(RwLock::new(None)),
            auto_approve_tool: Arc::new(RwLock::new(None)),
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

    /// 优雅关闭全部活跃会话的常驻子进程（先立停机屏障封锁新启动，再带上限超时回收全部已有子进程与后台守护协程）。
    pub async fn shutdown_all(&self) {
        self.engine.shutting_down.store(true, Ordering::SeqCst);
        let _ = self.bg_stop.send(true);
        let snapshot: Vec<Arc<LiveSession>> = self.lives.lock().await.values().cloned().collect();
        if !snapshot.is_empty() {
            let mut tasks = tokio::task::JoinSet::new();
            for live in snapshot {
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
        query: Option<&str>,
    ) -> Result<Vec<Session>, SessionError> {
        let mut sessions = self
            .engine
            .store
            .list_sessions(include_archived, query)
            .await
            .map_err(engine::map_store)?;
        self.overlay_live_sessions(&mut sessions).await;
        self.engine.enrich_sessions(&mut sessions).await;
        Ok(sessions)
    }

    /// 查询全部待决审批与提问（先扫内存活跃态，再补扫重启后尚未加载到内存的冷会话持久化 `deferred` 提问）。
    pub async fn list_pending(&self) -> (Vec<ApprovalRequest>, Vec<QuestionRequest>) {
        let lives: Vec<_> = self.lives.lock().await.values().cloned().collect();
        let mut approvals = Vec::new();
        let mut questions = Vec::new();
        let mut seen_ids = HashSet::with_capacity(lives.len());
        for live in lives {
            let state = live.inner.lock().await;
            seen_ids.insert(state.session.id.clone());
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
        match self.engine.store.list_sessions(false, None).await {
            Ok(sessions) => {
                for session in sessions {
                    if session.archived || seen_ids.contains(&session.id) {
                        continue;
                    }
                    let deferred = crate::sessions::records::load_pending_deferred_questions(
                        &self.engine,
                        &session.id,
                    )
                    .await;
                    questions.extend(deferred.into_iter().filter(|q| !q.awaiting_parent));
                }
            }
            Err(err) => {
                tracing::warn!("list_pending 扫描未加载会话异步提问失败: {err}");
            }
        }
        (approvals, questions)
    }

    pub async fn get_session_detail(
        &self,
        session_id: &str,
        limit: Option<u32>,
    ) -> Result<SessionDetail, SessionError> {
        crate::sessions::records::validate_session_id(session_id)?;
        let live = self.lives.lock().await.get(session_id).cloned();
        let (mut session, queue, queue_held, pending, pending_questions) = if let Some(live) = live
        {
            let state = live.inner.lock().await;
            (
                state.session.clone(),
                queue_snapshot(&state.queue),
                state.is_queue_held(),
                state.pending.clone(),
                state.pending_questions.clone(),
            )
        } else {
            let session = self.stored_session(session_id).await?;
            let deferred = if session.archived {
                Vec::new()
            } else {
                crate::sessions::records::load_pending_deferred_questions(&self.engine, &session.id)
                    .await
            };
            (session, Vec::new(), false, Vec::new(), deferred)
        };
        if !pending_questions.is_empty() && session.pending_summary.is_none() {
            session.pending_summary =
                crate::sessions::pump::compute_pending_summary(&pending, &pending_questions);
        }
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
        mut images: Vec<ImageAttachment>,
        steer: bool,
    ) -> Result<(bool, Option<String>), SessionError> {
        let started_at = Instant::now();
        let text = text.trim();
        if text.is_empty() && images.is_empty() {
            return Err(SessionError::InvalidInput("消息不能为空".into()));
        }
        check_message_text_bytes(text)?;
        let images_bytes = validate_message_images(&mut images)?;
        let images_count = images.len();
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let lock_started = Instant::now();
        let _action = live.action.lock().await;
        let lock_wait_ms = lock_started.elapsed().as_millis() as u64;
        let (busy, is_top_level) = {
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
            if busy {
                check_queue_text_budget(&state.queue, 0, text.len())?;
            }
            (busy, state.session.parent_id.is_none())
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
            state.clear_deferred_answer_owner(queue_id);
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
        let _reorder_guard = self.reorder_pin_lock.lock().await;
        let mut current = self
            .engine
            .store
            .list_sessions(false, None)
            .await
            .map_err(|e| SessionError::Storage(e.to_string()))?;
        self.overlay_live_sessions(&mut current).await;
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
            let _action = live.action.lock().await;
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

#[cfg(test)]
mod tests;
