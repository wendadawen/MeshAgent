//! 统一会话引擎：生命周期、排队插话、审批、打断与事件广播。

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Weak};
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
use crate::sessions::telemetry;
use crate::sessions::turn::{TurnSpec, enqueue, launch_turn};
use crate::storage::Store;

pub use controls::SwitchAgentParams;

/// 默认空闲休眠分钟数（回收后下次发消息按 `external_id` 自动恢复）。
pub const DEFAULT_IDLE_MINUTES: u32 = 15;
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// 会话历史单页默认拉取事件上限，保证长会话首屏秒开，支持向前翻页补齐更早历史。
const DEFAULT_HISTORY_PAGE_LIMIT: u32 = 300;
const MAX_HISTORY_PAGE_LIMIT: u32 = 2000;
/// 为会话元数据、队列和协议封装预留帧空间。
const HISTORY_PAGE_BYTES: usize = 16 * 1024 * 1024;

/// 会话详情：元数据、当前页历史事件、是否还有更早历史、内存队列与待处理审批/提问。
#[derive(Debug, Clone)]
pub struct SessionDetail {
    pub session: Session,
    pub events: Vec<EventEnvelope>,
    pub has_more: bool,
    pub queue: Vec<QueuedMessage>,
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
}

impl SessionManager {
    pub fn new(store: Arc<dyn Store>, providers: Arc<ProviderRegistry>, data_dir: PathBuf) -> Self {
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
        spawn_idle_reaper(
            Arc::downgrade(&lives),
            engine.clone(),
            Arc::clone(&idle_minutes),
        );
        Self {
            engine,
            lives,
            archive_locks: Mutex::new(HashMap::new()),
            idle_minutes,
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
        before_seq: Option<u64>,
        limit: Option<u32>,
    ) -> Result<SessionDetail, SessionError> {
        let (session, queue, pending, pending_questions) =
            if let Some(live) = self.lives.lock().await.get(session_id).cloned() {
                let state = live.inner.lock().await;
                (
                    state.session.clone(),
                    queue_snapshot(&state.queue),
                    state.pending.clone(),
                    state.pending_questions.clone(),
                )
            } else {
                let session = self.stored_session(session_id).await?;
                (session, Vec::new(), Vec::new(), Vec::new())
            };
        let page_limit = limit
            .unwrap_or(DEFAULT_HISTORY_PAGE_LIMIT)
            .clamp(1, MAX_HISTORY_PAGE_LIMIT);
        let (mut raw, telemetry_events) = if before_seq.is_none() {
            // 首次打开或切会话时并发读取最新一页事件与统计遥测，消除串行等待。
            let (raw_res, tel_res) = tokio::join!(
                self.engine.store.list_session_events_before(
                    &session.id,
                    None,
                    page_limit.saturating_add(1),
                ),
                self.engine.store.list_session_telemetry_events(&session.id),
            );
            (
                raw_res.map_err(engine::map_store)?,
                Some(tel_res.map_err(engine::map_store)?),
            )
        } else {
            let raw = self
                .engine
                .store
                .list_session_events_before(&session.id, before_seq, page_limit.saturating_add(1))
                .await
                .map_err(engine::map_store)?;
            (raw, None)
        };
        let mut has_more = raw.len() > page_limit as usize;
        if has_more {
            raw.remove(0);
            // 若 300 条页内完全落在单条超长回合中间（无任何边界），受控向前补查至首个边界（上限 2000 条），避免翻页腰斩。
            while has_more
                && raw.len() < MAX_HISTORY_PAGE_LIMIT as usize
                && !raw.iter().any(|env| is_page_boundary(&env.event))
                && let Some(oldest_seq) = raw.first().map(|e| e.seq)
            {
                // 物理读至少 64 条，按原逻辑页大小选取包含最近边界的那一组，避免 limit=1 逐条查库。
                let step = (MAX_HISTORY_PAGE_LIMIT - raw.len() as u32)
                    .min(page_limit * 64_u32.div_ceil(page_limit));
                let mut older = self
                    .engine
                    .store
                    .list_session_events_before(
                        &session.id,
                        Some(oldest_seq),
                        step.saturating_add(1),
                    )
                    .await
                    .map_err(engine::map_store)?;
                has_more = older.len() > step as usize;
                if has_more {
                    older.remove(0);
                }
                if older.is_empty() {
                    has_more = false;
                    break;
                }
                if step > page_limit
                    && let Some(distance) = older
                        .iter()
                        .rev()
                        .position(|env| is_page_boundary(&env.event))
                {
                    let keep = (distance as u32 + 1).next_multiple_of(page_limit) as usize;
                    if keep < older.len() {
                        older.drain(..older.len() - keep);
                        has_more = true;
                    }
                }
                older.append(&mut raw);
                raw = older;
            }
            if has_more {
                align_page_to_boundary(&mut raw);
            }
        }
        has_more |= trim_history_bytes(&mut raw, HISTORY_PAGE_BYTES)?;
        let stats = telemetry_events.map(|events| {
            let page_last_seq = raw.last().map_or(0, |e| e.seq);
            telemetry::build_session_stats(&events, page_last_seq)
        });
        Ok(SessionDetail {
            session,
            events: raw,
            has_more,
            queue,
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
            if state.queue.is_empty() && state.gate == QueueGate::Held {
                state.gate = QueueGate::Open;
            }
            Ok(removed)
        })
        .await
    }

    /// 扫描并休眠超过指定空闲时长的常驻驱动，运行中或待审批会话不会被回收。
    #[cfg(test)]
    pub(crate) async fn reap_idle_drivers(&self, min_idle: Duration) -> usize {
        sweep_idle(&self.lives, &self.engine, min_idle).await
    }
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

/// 直接统计 JSON 编码字节，不为内联图片再分配一份缓冲。至少保留最新事件以便游标推进。
fn trim_history_bytes(
    events: &mut Vec<EventEnvelope>,
    budget: usize,
) -> Result<bool, SessionError> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut bytes = Counter(2); // 数组方括号
    for (idx, event) in events.iter().enumerate().rev() {
        let newest = idx + 1 == events.len();
        bytes.0 += usize::from(!newest);
        serde_json::to_writer(&mut bytes, event)
            .map_err(|err| SessionError::Storage(format!("历史事件编码失败：{err}")))?;
        if bytes.0 > budget {
            let cut = idx + usize::from(!newest);
            events.drain(..cut);
            return Ok(cut > 0);
        }
    }
    Ok(false)
}

/// 若分页左端正好切在某回合中间，向后对齐到首个完整消息/回合边界，避免出现半截回合。
/// 被裁掉的前置碎事件仍小于 `events[0].seq`，会在下一次向前翻页时随所属回合完整拉回。
pub(super) fn align_page_to_boundary(events: &mut Vec<EventEnvelope>) {
    if events
        .first()
        .is_none_or(|env| is_page_boundary(&env.event))
    {
        return;
    }
    if let Some(cut) = events
        .iter()
        .enumerate()
        .skip(1)
        .find_map(|(idx, env)| is_page_boundary(&env.event).then_some(idx))
    {
        events.drain(..cut);
    }
}

fn is_page_boundary(event: &Event) -> bool {
    matches!(
        event,
        Event::UserMessage { .. } | Event::AgentSwitched { .. }
    )
}

mod controls;

#[cfg(test)]
mod tests;
