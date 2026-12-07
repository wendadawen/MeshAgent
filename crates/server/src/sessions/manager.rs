//! 统一会话引擎：生命周期、排队插话、审批、打断与事件广播。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use mesh_protocol::{
    ApprovalDecision, ApprovalRequest, DecisionActor, Event, EventEnvelope, ImageAttachment,
    PermissionMode, ProviderKind, QuestionRequest, QueuedMessage, Session, SessionStats,
    SessionStatus,
};
use mesh_providers::{EgressResolver, LocalEgressResolver, ProviderRegistry};
use tokio::sync::{Mutex, broadcast};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::handoff::{self, SwitchAgentParams};
use crate::sessions::live::{self, LiveSession, is_busy, normalize_restarted, provider_err};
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
        Self::with_egress(
            store,
            providers,
            Arc::new(LocalEgressResolver::new()),
            data_dir,
        )
    }

    pub fn with_egress(
        store: Arc<dyn Store>,
        providers: Arc<ProviderRegistry>,
        egress: Arc<dyn EgressResolver>,
        data_dir: PathBuf,
    ) -> Self {
        let (events, _) = broadcast::channel(2048);
        let engine = Engine {
            store,
            providers,
            egress,
            events,
            publish_lock: Arc::new(Mutex::new(())),
            shutting_down: Arc::new(AtomicBool::new(false)),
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

    /// 调整空闲休眠阈值（分钟，0 表示不休眠），下一次巡检即生效。
    pub fn set_idle_minutes(&self, minutes: u32) {
        self.idle_minutes.store(minutes, Ordering::Relaxed);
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
                live.force_stop().await;
            });
        }
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
    }

    /// 账号配置变更或删除后，立即停掉绑定该账号的活跃/空闲热进程，防止旧密钥或旧出口策略继续生效。
    pub async fn stop_sessions_for_account(&self, provider: ProviderKind, account_id: &str) {
        let is_default = mesh_providers::is_default_account_id(account_id);
        let snapshot: Vec<Arc<LiveSession>> = self.lives.lock().await.values().cloned().collect();
        let mut matched = Vec::new();
        for live in snapshot {
            let state = live.inner.lock().await;
            if state.session.provider != provider {
                continue;
            }
            let hit = if is_default {
                state.session.account_id.is_none()
                    || state.session.account_id.as_deref() == Some(account_id)
            } else {
                state.session.account_id.as_deref() == Some(account_id)
            };
            if hit && state.driver.is_some() {
                matched.push(Arc::clone(&live));
            }
        }
        for live in matched {
            live.force_stop().await;
            let session = {
                let mut state = live.inner.lock().await;
                state.session.process_alive = false;
                state.session.clone()
            };
            let _ = self.emit_session(&session).await;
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

    /// 查询指定厂商是否已注册。
    pub fn has_provider(&self, kind: ProviderKind) -> bool {
        self.engine.providers.get(kind).is_some()
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_session(
        &self,
        provider: ProviderKind,
        account_id: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        fast: bool,
        thinking: bool,
        cwd: Option<String>,
        title: Option<String>,
        permission: Option<PermissionMode>,
    ) -> Result<Session, SessionError> {
        self.insert_session(CreateParams {
            provider,
            account_id,
            model,
            effort,
            fast,
            thinking,
            cwd,
            title,
            permission,
        })
        .await
    }

    /// 会话中途无损切换执行 Agent 或账号（仅空闲/出错态允许）。
    pub async fn switch_session_agent(
        &self,
        params: SwitchAgentParams,
    ) -> Result<Session, SessionError> {
        let live = self.live_for(&params.session_id).await?;
        handoff::switch_agent(&self.engine, &live, params).await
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
        let mut stale = Vec::new();
        {
            let lives = self.lives.lock().await;
            for session in &mut sessions {
                if let Some(live) = lives.get(&session.id) {
                    *session = live.inner.lock().await.session.clone();
                    continue;
                }
                if is_busy(session.status) {
                    *session = normalize_restarted(session.clone());
                    stale.push(session.clone());
                }
            }
        }
        for session in stale {
            engine::persist(&self.engine, &session).await?;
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
                let stored = self.load_session(session_id).await?;
                let session = if is_busy(stored.status) {
                    let session = normalize_restarted(stored);
                    engine::persist(&self.engine, &session).await?;
                    session
                } else {
                    stored
                };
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
        let busy = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            is_busy(state.session.status)
        };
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

    /// 原子将排队中的消息提为立即插话/发送（单次锁内完成移队与发送，断线不丢消息）。
    pub async fn promote_queued_message(
        &self,
        session_id: &str,
        queue_id: &str,
    ) -> Result<(bool, Option<String>), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let (removed, sid, queue, busy) = {
            let mut state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            let Some(pos) = state.queue.iter().position(|item| item.id == queue_id) else {
                return Err(SessionError::NotFound(queue_id.to_owned()));
            };
            let Some(item) = state.queue.remove(pos) else {
                return Err(SessionError::NotFound(queue_id.to_owned()));
            };
            (
                item,
                state.session.id.clone(),
                live::queue_snapshot(&state.queue),
                is_busy(state.session.status),
            )
        };
        engine::publish(&self.engine, Some(&sid), Event::QueueUpdated { queue }).await?;
        if busy {
            let new_id = enqueue(&self.engine, &live, removed.text, removed.images, true).await?;
            let driver = live.inner.lock().await.driver.clone();
            if let Some(driver) = driver {
                driver.interrupt().await.map_err(provider_err)?;
            }
            return Ok((true, Some(new_id)));
        }
        live.ensure_driver(&self.engine).await?;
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
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let driver = {
            let state = live.inner.lock().await;
            if !state.pending.iter().any(|item| item.id == approval_id) {
                return Err(SessionError::NotFound(format!("审批不存在: {approval_id}")));
            }
            state.driver.clone()
        };
        let Some(driver) = driver else {
            return Err(SessionError::Provider("会话驱动未就绪".into()));
        };
        driver
            .respond_approval(approval_id, decision)
            .await
            .map_err(provider_err)?;
        let session = {
            let mut state = live.inner.lock().await;
            state.pending.retain(|item| item.id != approval_id);
            state.flush_wait_if_clear();
            if state.pending.is_empty() && state.pending_questions.is_empty() {
                state.session.status = SessionStatus::Running;
            }
            state.session.updated_at = now_ms();
            state.session.clone()
        };
        engine::persist(&self.engine, &session).await?;
        let sid = session.id.clone();
        engine::publish(
            &self.engine,
            Some(&sid),
            Event::ApprovalResolved {
                approval_id: approval_id.to_owned(),
                decision,
                resolved_by: DecisionActor::Human,
            },
        )
        .await?;
        self.emit_session(&session).await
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
    let snapshot: Vec<Arc<LiveSession>> = lives.lock().await.values().cloned().collect();
    let mut reaped = 0;
    for live in snapshot {
        if live.detach_if_idle(engine, Some(min_idle)).await {
            reaped += 1;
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
