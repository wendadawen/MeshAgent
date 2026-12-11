//! 统一会话引擎：生命周期、排队插话、审批、打断与事件广播。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use mesh_protocol::{
    ApprovalDecision, ApprovalRequest, DecisionActor, Event, EventEnvelope, ImageAttachment,
    ProviderKind, QuestionRequest, QueuedMessage, Session, SessionStats,
};
use mesh_providers::ProviderRegistry;
use tokio::sync::{Mutex, RwLock, broadcast};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::handoff::{self, SwitchAgentParams};
use crate::sessions::live::{self, LiveSession, is_busy, provider_err};
use crate::sessions::records::CreateParams;
use crate::sessions::telemetry;
use crate::sessions::turn::{begin_turn, enqueue};
use crate::storage::Store;

/// 默认空闲休眠分钟数（回收后下次发消息按 `external_id` 自动恢复）。
pub const DEFAULT_IDLE_MINUTES: u32 = 15;
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// 会话历史单页默认拉取事件上限，保证长会话首屏秒开，支持向前翻页补齐更早历史。
const DEFAULT_HISTORY_PAGE_LIMIT: u32 = 300;
const MAX_HISTORY_PAGE_LIMIT: u32 = 2000;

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
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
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

    pub async fn create_session(&self, params: CreateParams) -> Result<Session, SessionError> {
        self.insert_session(params).await
    }

    /// 会话中途无损切换执行 Agent（仅空闲/出错态允许）。
    pub async fn switch_session_agent(
        &self,
        params: SwitchAgentParams,
    ) -> Result<Session, SessionError> {
        let live = self.live_for(&params.session_id).await?;
        handoff::switch_agent(&self.engine, &live, params).await
    }

    /// 只解析当前会话自己的归档，防止外部链接通过同名文件或符号链接访问数据目录。
    pub(crate) async fn handoff_archive(
        &self,
        session_id: &str,
        requested: &Path,
    ) -> Result<Option<PathBuf>, SessionError> {
        let root = &self.engine.data_dir;
        if requested != handoff::archive_path(root, session_id) {
            return Ok(None);
        }
        let file = tokio::fs::canonicalize(requested)
            .await
            .map_err(|_| SessionError::NotFound("交接归档不存在".into()))?;
        let root = tokio::fs::canonicalize(root)
            .await
            .map_err(|_| SessionError::NotFound("交接归档不存在".into()))?;
        if file != handoff::archive_path(&root, session_id) {
            return Err(SessionError::InvalidInput("交接归档路径无效".into()));
        }
        Ok(Some(file))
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
        let lives = self.lives.lock().await;
        for session in &mut sessions {
            if let Some(live) = lives.get(&session.id) {
                *session = live.inner.lock().await.session.clone();
            }
        }
        Ok(sessions)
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
                    live::queue_snapshot(&state.queue),
                    state.pending.clone(),
                    state.pending_questions.clone(),
                )
            } else {
                let session = self.load_session(session_id).await?;
                (session, Vec::new(), Vec::new(), Vec::new())
            };
        let page_limit = limit
            .unwrap_or(DEFAULT_HISTORY_PAGE_LIMIT)
            .clamp(1, MAX_HISTORY_PAGE_LIMIT);
        let mut raw = self
            .engine
            .store
            .list_session_events_before(&session.id, before_seq, page_limit.saturating_add(1))
            .await
            .map_err(engine::map_store)?;
        let mut has_more = raw.len() > page_limit as usize;
        if has_more {
            raw.remove(0);
            // 若 300 条页内完全落在单条超长回合中间（无任何边界），受控向前补查至首个边界（上限 2000 条），避免翻页腰斩。
            while has_more
                && raw.len() < MAX_HISTORY_PAGE_LIMIT as usize
                && !raw.iter().any(|env| is_page_boundary(&env.event))
                && let Some(oldest_seq) = raw.first().map(|e| e.seq)
            {
                let step = (MAX_HISTORY_PAGE_LIMIT as usize)
                    .saturating_sub(raw.len())
                    .min(page_limit as usize) as u32;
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
                older.append(&mut raw);
                raw = older;
            }
            if has_more {
                align_page_to_boundary(&mut raw);
            }
        }
        // `/clear` 是当前视图起点：本页已触达清屏事件时保留完整原始事件，但不再继续向前翻页。
        if raw
            .iter()
            .any(|env| matches!(env.event, Event::SessionCleared))
        {
            has_more = false;
        }
        let stats = if before_seq.is_none() {
            let page_last_seq = raw.last().map_or(0, |e| e.seq);
            let telemetry_events = self
                .engine
                .store
                .list_session_telemetry_events(&session.id)
                .await
                .map_err(engine::map_store)?;
            Some(telemetry::build_session_stats(
                &telemetry_events,
                page_last_seq,
            ))
        } else {
            None
        };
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
        let text = text.trim();
        if text.is_empty() && images.is_empty() {
            return Err(SessionError::InvalidInput("消息不能为空".into()));
        }
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let (busy, deferred_resolved) = {
            let mut state = live.inner.lock().await;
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
            let mut resolved_ids = Vec::new();
            if !busy && has_deferred {
                state.pending_questions.retain(|q| {
                    if q.deferred {
                        resolved_ids.push(q.id.clone());
                        false
                    } else {
                        true
                    }
                });
            }
            (busy, resolved_ids)
        };
        if !deferred_resolved.is_empty() {
            for qid in deferred_resolved {
                let _ = engine::publish(
                    &self.engine,
                    Some(session_id),
                    Event::QuestionResolved {
                        question_id: qid,
                        answer: text.to_owned(),
                        resolved_by: mesh_protocol::DecisionActor::Human,
                    },
                )
                .await;
            }
        }
        if busy {
            let queue_id = enqueue(&self.engine, &live, text.to_owned(), images, steer).await?;
            if steer {
                let driver = live.inner.lock().await.driver.clone();
                if let Some(driver) = driver {
                    driver.interrupt().await.map_err(provider_err)?;
                }
            }
            return Ok((true, Some(queue_id)));
        }
        live.ensure_driver(&self.engine).await?;
        begin_turn(&self.engine, &live, text, images).await?;
        Ok((false, None))
    }

    /// 原子将排队中的消息提为立即插话/发送：忙时原地移至队首并打断，闲时先就绪驱动再出队防丢失。
    pub async fn promote_queued_message(
        &self,
        session_id: &str,
        queue_id: &str,
    ) -> Result<(bool, Option<String>), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let busy_promote = {
            let mut state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            let Some(pos) = state.queue.iter().position(|item| item.id == queue_id) else {
                return Err(SessionError::NotFound(queue_id.to_owned()));
            };
            if is_busy(state.session.status) {
                if let Some(item) = state.queue.remove(pos) {
                    state.hold_queue = false;
                    state.queue.push_front(item);
                }
                let sid = state.session.id.clone();
                let queue = live::queue_snapshot(&state.queue);
                let driver = state.driver.clone();
                Some((sid, queue, driver))
            } else {
                None
            }
        };
        if let Some((sid, queue, driver)) = busy_promote {
            engine::publish(&self.engine, Some(&sid), Event::QueueUpdated { queue }).await?;
            if let Some(driver) = driver {
                driver.interrupt().await.map_err(provider_err)?;
            }
            return Ok((true, Some(queue_id.to_owned())));
        }
        // 空闲态先拉起驱动，成功后再出队发送，确保拉起失败时不丢排队消息。
        live.ensure_driver(&self.engine).await?;
        let (removed, sid, queue) = {
            let mut state = live.inner.lock().await;
            let Some(pos) = state.queue.iter().position(|item| item.id == queue_id) else {
                return Err(SessionError::NotFound(queue_id.to_owned()));
            };
            let Some(item) = state.queue.remove(pos) else {
                return Err(SessionError::NotFound(queue_id.to_owned()));
            };
            state.hold_queue = false;
            (
                item,
                state.session.id.clone(),
                live::queue_snapshot(&state.queue),
            )
        };
        engine::publish(&self.engine, Some(&sid), Event::QueueUpdated { queue }).await?;
        begin_turn(&self.engine, &live, &removed.text, removed.images).await?;
        Ok((false, None))
    }

    pub async fn cancel_queued_message(
        &self,
        session_id: &str,
        queue_id: &str,
    ) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let (found, session_id, queue) = {
            let mut state = live.inner.lock().await;
            let before = state.queue.len();
            state.queue.retain(|item| item.id != queue_id);
            (
                state.queue.len() != before,
                state.session.id.clone(),
                live::queue_snapshot(&state.queue),
            )
        };
        if !found {
            return Err(SessionError::NotFound(format!(
                "队列消息不存在: {queue_id}"
            )));
        }
        engine::publish(
            &self.engine,
            Some(&session_id),
            Event::QueueUpdated { queue },
        )
        .await?;
        Ok(())
    }

    pub async fn interrupt_session(&self, session_id: &str) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let driver = {
            let mut state = live.inner.lock().await;
            if !is_busy(state.session.status) {
                return Err(SessionError::Idle);
            }
            state.hold_queue = true;
            state.driver.clone()
        };
        let Some(driver) = driver else {
            let mut state = live.inner.lock().await;
            state.hold_queue = false;
            return Err(SessionError::Provider("没有活跃的驱动会话".into()));
        };
        if let Err(err) = driver.interrupt().await {
            live.inner.lock().await.hold_queue = false;
            return Err(provider_err(err));
        }
        Ok(())
    }

    pub async fn respond_approval(
        &self,
        session_id: &str,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), SessionError> {
        self.respond_approval_as(session_id, approval_id, decision, DecisionActor::Human)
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
            && state.driver.is_none()
            && !is_busy(state.session.status)
            && state.queue.is_empty()
            && state.system_queue.is_empty()
            && state.pending.is_empty()
            && state.pending_questions.is_empty()
            && state.pending_handoff.is_none()
            && state.idle_elapsed(now_ms()) >= min_idle
        {
            evict_candidates.push(id);
        }
    }
    if !evict_candidates.is_empty() {
        let mut map = lives.lock().await;
        for id in evict_candidates {
            let can_evict = map.get(&id).is_some_and(|live| {
                live.action.try_lock().is_ok()
                    && live.inner.try_lock().is_ok_and(|st| {
                        st.driver.is_none()
                            && !is_busy(st.session.status)
                            && st.queue.is_empty()
                            && st.system_queue.is_empty()
                            && st.pending.is_empty()
                            && st.pending_questions.is_empty()
                            && st.pending_handoff.is_none()
                    })
            });
            if can_evict {
                map.remove(&id);
            }
        }
    }
    reaped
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
        Event::UserMessage { .. } | Event::SessionCleared | Event::AgentSwitched { .. }
    )
}

#[cfg(test)]
mod tests;
