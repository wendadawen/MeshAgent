//! 活跃会话内存态：驱动句柄、排队消息与待审批列表。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mesh_protocol::{ApprovalRequest, QueuedMessage, Session, SessionStatus};
use mesh_providers::{DriverSession, ProviderError, SessionLaunchSpec};
use tokio::sync::Mutex;

use crate::sessions::engine::{Engine, now_ms};
use crate::sessions::manager::SessionError;
use crate::sessions::pump;

/// 进程内正在托管的会话。
pub(super) struct LiveSession {
    pub inner: Mutex<LiveState>,
    /// 串行化发消息、打断与轮次收尾，避免队列和状态交错。
    pub action: Mutex<()>,
    open_gate: Mutex<()>,
}

pub(super) struct LiveState {
    pub session: Session,
    pub driver: Option<Arc<dyn DriverSession>>,
    pub queue: VecDeque<QueuedMessage>,
    pub pending: Vec<ApprovalRequest>,
    pub turn_id: Option<String>,
    /// 手动打断后，本轮结束不要自动拉起队列。
    pub hold_queue: bool,
    pub(super) driver_gen: u64,
    /// 最近一次活跃时间（用于空闲超时休眠热进程）。
    pub last_activity: Instant,
}

pub(super) fn is_busy(status: SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::Running | SessionStatus::WaitingApproval
    )
}

/// 进程重启后内存里没有驱动，库里残留的运行态一律视为空闲。
pub(super) fn normalize_restarted(mut session: Session) -> Session {
    if is_busy(session.status) {
        session.status = SessionStatus::Idle;
        session.updated_at = now_ms();
    }
    session
}

impl LiveSession {
    pub(super) fn new(session: Session) -> Self {
        Self {
            inner: Mutex::new(LiveState {
                session,
                driver: None,
                queue: VecDeque::new(),
                pending: Vec::new(),
                turn_id: None,
                hold_queue: false,
                driver_gen: 0,
                last_activity: Instant::now(),
            }),
            action: Mutex::new(()),
            open_gate: Mutex::new(()),
        }
    }

    /// 懒加载或按 `external_id` 恢复底层驱动，并只启动一路事件泵。
    pub(super) async fn ensure_driver(
        self: &Arc<Self>,
        engine: &Engine,
    ) -> Result<(), SessionError> {
        let _gate = self.open_gate.lock().await;
        if self.inner.lock().await.driver.is_some() {
            return Ok(());
        }
        let session = self.inner.lock().await.session.clone();
        let provider = engine.providers.get(session.provider).ok_or_else(|| {
            SessionError::Provider(format!("未注册厂商: {}", session.provider.as_str()))
        })?;
        let mcp_servers = engine
            .store
            .list_external_mcps()
            .await
            .map_err(|err| SessionError::Storage(err.to_string()))?;
        let spec = SessionLaunchSpec {
            session_id: session.id.clone(),
            cwd: PathBuf::from(&session.cwd),
            model: session.model.clone(),
            permission: session.permission,
            external_id: session.external_id.clone(),
            env: Vec::new(),
            mcp_servers,
        };
        let (boxed, rx) = provider
            .open(spec)
            .await
            .map_err(|err| SessionError::Provider(err.to_string()))?;
        let driver: Arc<dyn DriverSession> = Arc::from(boxed);
        let generation = {
            let mut state = self.inner.lock().await;
            if state.driver.is_some() {
                drop(state);
                stop_driver(driver).await;
                return Ok(());
            }
            state.driver_gen = state.driver_gen.saturating_add(1);
            let generation = state.driver_gen;
            state.driver = Some(Arc::clone(&driver));
            state.last_activity = Instant::now();
            generation
        };
        let engine = engine.clone();
        let live = Arc::clone(self);
        tokio::spawn(async move {
            pump::run_pump(rx, engine, live, generation).await;
        });
        Ok(())
    }

    /// 刷新活跃时间戳，推迟空闲休眠。
    pub(super) async fn touch(&self) {
        self.inner.lock().await.last_activity = Instant::now();
    }

    /// 若会话当前空闲（且满足最短空闲时长），分离并关闭常驻驱动释放内存。
    pub(super) async fn detach_if_idle(&self, min_idle: Option<Duration>) -> bool {
        let _action = match min_idle {
            Some(_) => match self.action.try_lock() {
                Ok(guard) => guard,
                Err(_) => return false,
            },
            None => self.action.lock().await,
        };
        let driver = {
            let mut state = self.inner.lock().await;
            if state.driver.is_none()
                || is_busy(state.session.status)
                || !state.queue.is_empty()
                || !state.pending.is_empty()
            {
                return false;
            }
            if let Some(limit) = min_idle
                && state.last_activity.elapsed() < limit
            {
                return false;
            }
            state.driver_gen = state.driver_gen.saturating_add(1);
            state.driver.take()
        };
        if let Some(driver) = driver {
            stop_driver(driver).await;
            return true;
        }
        false
    }

    /// 服务端停机时强制分离并停止底层驱动子进程，避免残留常驻进程。
    pub(super) async fn force_stop(&self) {
        let driver = {
            let mut state = self.inner.lock().await;
            state.driver_gen = state.driver_gen.saturating_add(1);
            state.driver.take()
        };
        if let Some(driver) = driver {
            stop_driver(driver).await;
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
