//! 统一会话引擎：生命周期、排队插话、审批、打断与事件广播。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use mesh_protocol::{
    ApprovalDecision, ApprovalRequest, DecisionActor, Event, EventEnvelope, ImageAttachment,
    PermissionMode, ProviderKind, QuestionRequest, QueuedMessage, Session, SessionStatus,
};
use mesh_providers::ProviderRegistry;
use tokio::sync::{Mutex, broadcast};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{self, LiveSession, is_busy, normalize_restarted, provider_err};
use crate::sessions::records::CreateParams;
use crate::sessions::turn::{begin_turn, enqueue};
use crate::storage::Store;

/// 默认空闲休眠分钟数（回收后下次发消息按 `external_id` 自动恢复）。
pub const DEFAULT_IDLE_MINUTES: u32 = 15;
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// 会话详情：元数据、历史事件、内存队列与待处理审批/提问。
#[derive(Debug, Clone)]
pub struct SessionDetail {
    pub session: Session,
    pub events: Vec<EventEnvelope>,
    pub queue: Vec<QueuedMessage>,
    pub pending_approvals: Vec<ApprovalRequest>,
    pub pending_questions: Vec<QuestionRequest>,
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
        let lives = Arc::new(Mutex::new(HashMap::new()));
        let idle_minutes = Arc::new(AtomicU32::new(DEFAULT_IDLE_MINUTES));
        spawn_idle_reaper(Arc::downgrade(&lives), Arc::clone(&idle_minutes));
        Self {
            engine: Engine {
                store,
                providers,
                events,
                data_dir,
            },
            lives,
            idle_minutes,
        }
    }

    /// 调整空闲休眠阈值（分钟，0 表示不休眠），下一次巡检即生效。
    pub fn set_idle_minutes(&self, minutes: u32) {
        self.idle_minutes.store(minutes, Ordering::Relaxed);
    }

    /// 优雅关闭全部活跃会话的常驻子进程（带上限超时，避免单个卡死子进程阻塞停机）。
    pub async fn shutdown_all(&self) {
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

    /// 订阅全局带序号实时事件流。
    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.engine.events.subscribe()
    }

    /// 查询指定厂商是否已注册。
    pub fn has_provider(&self, kind: ProviderKind) -> bool {
        self.engine.providers.get(kind).is_some()
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_session(
        &self,
        provider: ProviderKind,
        model: Option<String>,
        effort: Option<String>,
        fast: bool,
        cwd: Option<String>,
        title: Option<String>,
        permission: Option<PermissionMode>,
    ) -> Result<Session, SessionError> {
        self.insert_session(CreateParams {
            provider,
            model,
            effort,
            fast,
            cwd,
            title,
            permission,
        })
        .await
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
                session.context_limit = self.context_limit(session.provider, &session.model);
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
        let events = self
            .engine
            .store
            .list_session_events(&session.id, 2000)
            .await
            .map_err(engine::map_store)?;
        Ok(SessionDetail {
            session,
            events,
            queue,
            pending_approvals: pending,
            pending_questions,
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
        sweep_idle(&self.lives, min_idle).await
    }
}

fn spawn_idle_reaper(
    lives: Weak<Mutex<HashMap<String, Arc<LiveSession>>>>,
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
            let reaped = sweep_idle(&map, Duration::from_secs(u64::from(minutes) * 60)).await;
            if reaped > 0 {
                tracing::info!("已空闲休眠 {reaped} 个常驻会话进程");
            }
        }
    });
}

async fn sweep_idle(lives: &Mutex<HashMap<String, Arc<LiveSession>>>, min_idle: Duration) -> usize {
    let snapshot: Vec<Arc<LiveSession>> = lives.lock().await.values().cloned().collect();
    let mut reaped = 0;
    for live in snapshot {
        if live.detach_if_idle(Some(min_idle)).await {
            reaped += 1;
        }
    }
    reaped
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use mesh_protocol::{
        ApprovalDecision, Event, EventEnvelope, PermissionMode, ProviderKind, SessionStatus,
    };
    use mesh_protocol::{ModelInfo, ProviderInfo};
    use mesh_providers::{
        DriverEvent, DriverSession, ProviderError, ProviderRegistry, SessionDriver,
        SessionLaunchSpec, TurnInput,
    };
    use tokio::sync::{Mutex, mpsc};

    use crate::sessions::SessionManager;
    use crate::storage::SqliteStore;

    struct FakeDriver {
        log: Arc<Mutex<Vec<String>>>,
        interrupts: Arc<AtomicUsize>,
        approvals: Arc<Mutex<Vec<(String, ApprovalDecision)>>>,
    }

    struct FakeSession {
        tx: mpsc::UnboundedSender<DriverEvent>,
        log: Arc<Mutex<Vec<String>>>,
        interrupts: Arc<AtomicUsize>,
        approvals: Arc<Mutex<Vec<(String, ApprovalDecision)>>>,
    }

    #[async_trait]
    impl DriverSession for FakeSession {
        async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
            let text = input.text;
            self.log.lock().await.push(text.clone());
            let _ = self.tx.send(DriverEvent::ExternalId {
                external_id: "ext-1".into(),
            });
            if text == "block" {
                let _ = self.tx.send(DriverEvent::ApprovalRequested {
                    approval_id: "ap-1".into(),
                    tool_name: "shell".into(),
                    summary: "执行命令".into(),
                    detail: None,
                });
                return Ok(());
            }
            let _ = self.tx.send(DriverEvent::TextDelta {
                text: format!("echo:{text}"),
            });
            let _ = self.tx.send(DriverEvent::TurnFinished {
                ok: true,
                interrupted: false,
                error: None,
                usage: None,
            });
            Ok(())
        }

        async fn respond_approval(
            &self,
            approval_id: &str,
            decision: ApprovalDecision,
        ) -> Result<(), ProviderError> {
            self.approvals
                .lock()
                .await
                .push((approval_id.to_owned(), decision));
            let _ = self.tx.send(DriverEvent::TurnFinished {
                ok: true,
                interrupted: false,
                error: None,
                usage: None,
            });
            Ok(())
        }

        async fn interrupt(&self) -> Result<(), ProviderError> {
            self.interrupts.fetch_add(1, Ordering::SeqCst);
            let _ = self.tx.send(DriverEvent::TurnFinished {
                ok: false,
                interrupted: true,
                error: Some("已打断".into()),
                usage: None,
            });
            Ok(())
        }

        async fn set_model(
            &self,
            _model: &str,
            _effort: Option<&str>,
            _fast: bool,
        ) -> Result<(), ProviderError> {
            Ok(())
        }

        async fn set_permission(&self, _permission: PermissionMode) -> Result<(), ProviderError> {
            Ok(())
        }

        async fn compact(&self) -> Result<(), ProviderError> {
            let _ = self.tx.send(DriverEvent::ContextUpdated { used: 32 });
            let _ = self.tx.send(DriverEvent::TurnFinished {
                ok: true,
                interrupted: false,
                error: None,
                usage: None,
            });
            Ok(())
        }

        async fn stop(&self) -> Result<(), ProviderError> {
            Ok(())
        }
    }

    #[async_trait]
    impl SessionDriver for FakeDriver {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Mock
        }

        async fn probe(&self) -> ProviderInfo {
            ProviderInfo {
                kind: ProviderKind::Mock,
                label: "Fake".into(),
                available: true,
                version: Some("0".into()),
                models: vec![ModelInfo {
                    id: "fake-model".into(),
                    label: "Fake".into(),
                    efforts: vec!["medium".into()],
                    default_effort: Some("medium".into()),
                    supports_fast: false,
                    supports_image: true,
                }],
                default_model: Some("fake-model".into()),
            }
        }

        async fn open(
            &self,
            _spec: SessionLaunchSpec,
        ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError>
        {
            let (tx, rx) = mpsc::unbounded_channel();
            let session = FakeSession {
                tx,
                log: Arc::clone(&self.log),
                interrupts: Arc::clone(&self.interrupts),
                approvals: Arc::clone(&self.approvals),
            };
            Ok((Box::new(session), rx))
        }
    }

    struct Harness {
        manager: SessionManager,
        log: Arc<Mutex<Vec<String>>>,
        interrupts: Arc<AtomicUsize>,
        approvals: Arc<Mutex<Vec<(String, ApprovalDecision)>>>,
        dir: std::path::PathBuf,
    }

    async fn harness() -> Result<Harness, String> {
        let dir = std::env::temp_dir().join(format!("mesh-ses-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|err| err.to_string())?;
        let log = Arc::new(Mutex::new(Vec::new()));
        let interrupts = Arc::new(AtomicUsize::new(0));
        let approvals = Arc::new(Mutex::new(Vec::new()));
        let fake = Arc::new(FakeDriver {
            log: Arc::clone(&log),
            interrupts: Arc::clone(&interrupts),
            approvals: Arc::clone(&approvals),
        });
        let store = SqliteStore::open_in_memory()
            .await
            .map_err(|err| err.to_string())?;
        let mut registry = ProviderRegistry::new();
        registry.register(fake);
        Ok(Harness {
            manager: SessionManager::new(Arc::new(store), Arc::new(registry), dir.clone()),
            log,
            interrupts,
            approvals,
            dir,
        })
    }

    async fn wait_event(
        rx: &mut tokio::sync::broadcast::Receiver<EventEnvelope>,
        mut pred: impl FnMut(&Event) -> bool,
    ) -> Result<(), String> {
        let result = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match rx.recv().await {
                    Ok(envelope) if pred(&envelope.event) => return Ok(()),
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(err) => return Err(err.to_string()),
                }
            }
        })
        .await;
        match result {
            Ok(inner) => inner,
            Err(_) => Err("等待事件超时".into()),
        }
    }

    #[tokio::test]
    async fn creates_session_and_runs_turn() -> Result<(), String> {
        let Harness { manager, dir, .. } = harness().await?;
        assert!(
            manager
                .create_session(
                    ProviderKind::Mock,
                    None,
                    None,
                    false,
                    Some("/missing".into()),
                    None,
                    None,
                )
                .await
                .is_err()
        );
        assert!(
            manager
                .create_session(
                    ProviderKind::Codex,
                    None,
                    None,
                    false,
                    Some(dir.to_string_lossy().into()),
                    None,
                    None,
                )
                .await
                .is_err()
        );
        let mut rx = manager.subscribe();
        // 不传 cwd 时属于无项目会话，后台自动分配沙箱目录。
        let no_proj = manager
            .create_session(
                ProviderKind::Mock,
                None,
                None,
                false,
                None,
                Some("无项目".into()),
                None,
            )
            .await
            .map_err(|err| err.to_string())?;
        assert!(no_proj.cwd.is_none());
        let (queued, queue_id) = manager
            .send_message(&no_proj.id, "hello", Vec::new(), false)
            .await
            .map_err(|err| err.to_string())?;
        assert!(!queued);
        assert!(queue_id.is_none());
        wait_event(&mut rx, |event| {
            matches!(event, Event::TurnFinished { ok: true, .. })
        })
        .await?;
        assert!(
            dir.join("sessions")
                .join(&no_proj.id)
                .join("workspace")
                .is_dir()
        );

        let detail = manager
            .get_session_detail(&no_proj.id)
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(detail.session.status, SessionStatus::Idle);
        assert_eq!(detail.session.external_id.as_deref(), Some("ext-1"));
        assert_eq!(detail.session.effort.as_deref(), Some("medium"));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(())
    }

    #[tokio::test]
    async fn untitled_session_takes_first_message_as_title() -> Result<(), String> {
        let Harness { manager, dir, .. } = harness().await?;
        let cwd = Some(dir.to_string_lossy().into_owned());
        let mut rx = manager.subscribe();
        let untitled = manager
            .create_session(
                ProviderKind::Mock,
                None,
                None,
                false,
                cwd.clone(),
                None,
                None,
            )
            .await
            .map_err(|err| err.to_string())?;
        assert!(untitled.title.is_empty());
        manager
            .send_message(
                &untitled.id,
                "  帮我检查\n一下全量测试的失败用例并逐个修复  ",
                Vec::new(),
                false,
            )
            .await
            .map_err(|err| err.to_string())?;
        wait_event(&mut rx, |event| matches!(event, Event::TurnFinished { .. })).await?;
        let renamed = manager
            .load_session(&untitled.id)
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(renamed.title, "帮我检查 一下全量测试的失败用例并逐");

        let named = manager
            .create_session(
                ProviderKind::Mock,
                None,
                None,
                false,
                cwd,
                Some("自定义".into()),
                None,
            )
            .await
            .map_err(|err| err.to_string())?;
        manager
            .send_message(&named.id, "hello", Vec::new(), false)
            .await
            .map_err(|err| err.to_string())?;
        wait_event(&mut rx, |event| matches!(event, Event::TurnFinished { .. })).await?;
        let kept = manager
            .load_session(&named.id)
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(kept.title, "自定义");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(())
    }

    #[tokio::test]
    async fn queues_steers_and_cancels() -> Result<(), String> {
        let Harness {
            manager,
            log,
            interrupts,
            dir,
            ..
        } = harness().await?;
        let mut rx = manager.subscribe();
        let session = manager
            .create_session(
                ProviderKind::Mock,
                Some("fake-model".into()),
                None,
                false,
                Some(dir.to_string_lossy().into_owned()),
                None,
                Some(PermissionMode::Ask),
            )
            .await
            .map_err(|err| err.to_string())?;
        manager
            .send_message(&session.id, "block", Vec::new(), false)
            .await
            .map_err(|err| err.to_string())?;
        wait_event(&mut rx, |event| {
            matches!(event, Event::ApprovalRequested { .. })
        })
        .await?;
        let (queued, drop_id) = manager
            .send_message(&session.id, "drop", Vec::new(), false)
            .await
            .map_err(|err| err.to_string())?;
        assert!(queued);
        let drop_id = drop_id.ok_or("缺少队列 ID")?;
        manager
            .cancel_queued_message(&session.id, &drop_id)
            .await
            .map_err(|err| err.to_string())?;
        let detail = manager
            .get_session_detail(&session.id)
            .await
            .map_err(|err| err.to_string())?;
        assert!(detail.queue.is_empty());
        assert_eq!(detail.session.status, SessionStatus::WaitingApproval);
        let (queued, _) = manager
            .send_message(&session.id, "later", Vec::new(), false)
            .await
            .map_err(|err| err.to_string())?;
        assert!(queued);
        let (queued, _) = manager
            .send_message(&session.id, "now", Vec::new(), true)
            .await
            .map_err(|err| err.to_string())?;
        assert!(queued);
        let mut finished = 0;
        wait_event(&mut rx, |event| {
            if matches!(event, Event::TurnFinished { ok: true, .. }) {
                finished += 1;
            }
            finished == 2
        })
        .await?;
        assert_eq!(interrupts.load(Ordering::SeqCst), 1);
        assert_eq!(
            log.lock().await.clone(),
            vec!["block".to_owned(), "now".to_owned(), "later".to_owned()]
        );
        let detail = manager
            .get_session_detail(&session.id)
            .await
            .map_err(|err| err.to_string())?;
        assert!(detail.queue.is_empty());
        assert_eq!(detail.session.status, SessionStatus::Idle);
        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(())
    }

    #[tokio::test]
    async fn approval_and_interrupt_hold_queue() -> Result<(), String> {
        let Harness {
            manager,
            log,
            interrupts,
            approvals,
            dir,
        } = harness().await?;
        let mut rx = manager.subscribe();
        let session = manager
            .create_session(
                ProviderKind::Mock,
                None,
                None,
                false,
                Some(dir.to_string_lossy().into_owned()),
                None,
                None,
            )
            .await
            .map_err(|err| err.to_string())?;
        manager
            .send_message(&session.id, "block", Vec::new(), false)
            .await
            .map_err(|err| err.to_string())?;
        wait_event(&mut rx, |event| {
            matches!(event, Event::ApprovalRequested { .. })
        })
        .await?;
        let (queued, queue_id) = manager
            .send_message(&session.id, "later", Vec::new(), false)
            .await
            .map_err(|err| err.to_string())?;
        assert!(queued);
        assert!(queue_id.is_some());
        manager
            .interrupt_session(&session.id)
            .await
            .map_err(|err| err.to_string())?;
        wait_event(&mut rx, |event| {
            matches!(
                event,
                Event::TurnFinished {
                    ok: false,
                    interrupted: true,
                    ..
                }
            )
        })
        .await?;
        let detail = manager
            .get_session_detail(&session.id)
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(detail.queue.len(), 1);
        assert_eq!(detail.session.status, SessionStatus::Idle);
        assert!(detail.pending_approvals.is_empty());
        assert_eq!(interrupts.load(Ordering::SeqCst), 1);
        assert_eq!(log.lock().await.clone(), vec!["block".to_owned()]);
        let queued_id = detail.queue[0].id.clone();
        manager
            .cancel_queued_message(&session.id, &queued_id)
            .await
            .map_err(|err| err.to_string())?;

        manager
            .send_message(&session.id, "block", Vec::new(), false)
            .await
            .map_err(|err| err.to_string())?;
        wait_event(&mut rx, |event| {
            matches!(event, Event::ApprovalRequested { .. })
        })
        .await?;
        let pending = manager
            .get_session_detail(&session.id)
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(pending.session.status, SessionStatus::WaitingApproval);
        assert_eq!(pending.pending_approvals.len(), 1);
        manager
            .respond_approval(&session.id, "ap-1", ApprovalDecision::Allow)
            .await
            .map_err(|err| err.to_string())?;
        wait_event(&mut rx, |event| {
            matches!(event, Event::TurnFinished { ok: true, .. })
        })
        .await?;
        let done = manager
            .get_session_detail(&session.id)
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(done.session.status, SessionStatus::Idle);
        assert!(done.pending_approvals.is_empty());
        let decisions = approvals.lock().await.clone();
        assert_eq!(decisions, vec![("ap-1".into(), ApprovalDecision::Allow)]);
        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(())
    }

    #[tokio::test]
    async fn compact_runs_lifecycle_and_rejects_busy() -> Result<(), String> {
        let Harness { manager, dir, .. } = harness().await?;
        let mut rx = manager.subscribe();
        let session = manager
            .create_session(
                ProviderKind::Mock,
                None,
                None,
                false,
                Some(dir.to_string_lossy().into_owned()),
                None,
                None,
            )
            .await
            .map_err(|err| err.to_string())?;
        manager
            .compact_session(&session.id)
            .await
            .map_err(|err| err.to_string())?;
        wait_event(&mut rx, |event| {
            matches!(event, Event::TurnFinished { ok: true, .. })
        })
        .await?;
        let detail = manager
            .get_session_detail(&session.id)
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(detail.session.status, SessionStatus::Idle);
        assert_eq!(detail.session.context_used, Some(32));

        manager
            .send_message(&session.id, "block", Vec::new(), false)
            .await
            .map_err(|err| err.to_string())?;
        wait_event(&mut rx, |event| {
            matches!(event, Event::ApprovalRequested { .. })
        })
        .await?;
        assert!(manager.compact_session(&session.id).await.is_err());

        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(())
    }

    #[tokio::test]
    async fn archive_and_idle_reap_release_idle_drivers_but_keep_busy() -> Result<(), String> {
        let Harness {
            manager, dir, log, ..
        } = harness().await?;
        let mut rx = manager.subscribe();
        let cwd = Some(dir.to_string_lossy().into_owned());
        let idle_s = manager
            .create_session(
                ProviderKind::Mock,
                None,
                None,
                false,
                cwd.clone(),
                None,
                None,
            )
            .await
            .map_err(|err| err.to_string())?;
        let busy_s = manager
            .create_session(ProviderKind::Mock, None, None, false, cwd, None, None)
            .await
            .map_err(|err| err.to_string())?;

        manager
            .send_message(&idle_s.id, "hello", Vec::new(), false)
            .await
            .map_err(|err| err.to_string())?;
        wait_event(&mut rx, |event| {
            matches!(event, Event::TurnFinished { ok: true, .. })
        })
        .await?;
        manager
            .send_message(&busy_s.id, "block", Vec::new(), false)
            .await
            .map_err(|err| err.to_string())?;
        wait_event(&mut rx, |event| {
            matches!(event, Event::ApprovalRequested { .. })
        })
        .await?;

        let reaped = manager.reap_idle_drivers(Duration::ZERO).await;
        assert_eq!(reaped, 1);
        assert!(manager.driver_of(&idle_s.id).await.is_none());
        assert!(manager.driver_of(&busy_s.id).await.is_some());

        manager
            .send_message(&idle_s.id, "again", Vec::new(), false)
            .await
            .map_err(|err| err.to_string())?;
        wait_event(&mut rx, |event| {
            matches!(event, Event::TurnFinished { ok: true, .. })
        })
        .await?;
        assert!(manager.driver_of(&idle_s.id).await.is_some());

        manager
            .archive_session(&idle_s.id, true)
            .await
            .map_err(|err| err.to_string())?;
        assert!(manager.driver_of(&idle_s.id).await.is_none());
        assert_eq!(log.lock().await.as_slice(), ["hello", "block", "again"]);

        manager.shutdown_all().await;
        assert!(manager.driver_of(&busy_s.id).await.is_none());

        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(())
    }

    #[tokio::test]
    async fn clear_session_resets_context_keeps_history_and_rejects_busy() -> Result<(), String> {
        let Harness { manager, dir, .. } = harness().await?;
        let mut rx = manager.subscribe();
        let session = manager
            .create_session(
                ProviderKind::Mock,
                None,
                None,
                false,
                Some(dir.to_string_lossy().into_owned()),
                None,
                None,
            )
            .await
            .map_err(|err| err.to_string())?;
        manager
            .send_message(&session.id, "first", Vec::new(), false)
            .await
            .map_err(|err| err.to_string())?;
        wait_event(&mut rx, |event| {
            matches!(event, Event::TurnFinished { ok: true, .. })
        })
        .await?;
        let before = manager
            .get_session_detail(&session.id)
            .await
            .map_err(|err| err.to_string())?;
        assert!(before.session.external_id.is_some());

        let cleared = manager
            .clear_session(&session.id)
            .await
            .map_err(|err| err.to_string())?;
        assert!(cleared.external_id.is_none());
        assert_eq!(cleared.context_used, Some(0));
        assert!(manager.driver_of(&session.id).await.is_none());

        let after = manager
            .get_session_detail(&session.id)
            .await
            .map_err(|err| err.to_string())?;
        assert!(
            after
                .events
                .iter()
                .any(|env| matches!(env.event, Event::UserMessage { .. }))
        );
        assert!(
            after
                .events
                .iter()
                .any(|env| matches!(env.event, Event::SessionCleared))
        );

        manager
            .send_message(&session.id, "block", Vec::new(), false)
            .await
            .map_err(|err| err.to_string())?;
        wait_event(&mut rx, |event| {
            matches!(event, Event::ApprovalRequested { .. })
        })
        .await?;
        assert!(manager.clear_session(&session.id).await.is_err());

        manager.shutdown_all().await;
        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(())
    }
}
