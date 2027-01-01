//! 父子权限天花板、级联降级兜底收驱与重同步重试耗尽回归测试。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use mesh_protocol::{
    ApprovalDecision, CollabTurn, CollabTurnStatus, PermissionMode, ProviderKind, SessionStatus,
    TurnKind,
};
use mesh_providers::{DriverProcessStatus, DriverSession, ProviderError, TurnInput};

use super::*;
use crate::sessions::CreateChildParams;
use crate::sessions::records::CreateParams;
use crate::sessions::test_support::{TestHub, TestResult};

struct PermDriver {
    fail: bool,
    seen: Arc<StdMutex<Vec<PermissionMode>>>,
    on_set_permission: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl PermDriver {
    fn new(fail: bool, seen: Arc<StdMutex<Vec<PermissionMode>>>) -> Self {
        Self {
            fail,
            seen,
            on_set_permission: None,
        }
    }
}

#[async_trait::async_trait]
impl DriverSession for PermDriver {
    async fn warm_up(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn send_turn(&self, _: TurnInput) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn steer(&self, _: &TurnInput) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn interrupt(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn compact(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn respond_question(
        &self,
        _: &str,
        _: &[mesh_protocol::QuestionAnswer],
    ) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn set_model(
        &self,
        _: &str,
        _: Option<&str>,
        _: bool,
        _: bool,
        _: Option<&str>,
    ) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn set_permission(&self, p: PermissionMode) -> Result<(), ProviderError> {
        if let Some(cb) = &self.on_set_permission {
            cb();
        }
        if self.fail {
            return Err(ProviderError::Process("refused".into()));
        }
        crate::util::lock_unpoisoned(&self.seen).push(p);
        Ok(())
    }
    async fn process_status(&self) -> DriverProcessStatus {
        DriverProcessStatus {
            alive: true,
            pid: None,
        }
    }
    async fn stop(&self) -> Result<(), ProviderError> {
        Ok(())
    }
}

fn parent_params(title: &str) -> CreateParams {
    CreateParams {
        provider: ProviderKind::Mock,
        model: Some("mock-a".into()),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        cwd: None,
        title: Some(title.into()),
        permission: Some(PermissionMode::Auto),
    }
}

fn child_params(id: &str, parent_id: &str) -> CreateChildParams {
    CreateChildParams {
        id: id.into(),
        parent_id: parent_id.into(),
        title: "子".into(),
        provider: ProviderKind::Mock,
        model: "mock-a".into(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        cwd: None,
        permission: PermissionMode::Auto,
    }
}

#[tokio::test]
async fn parent_downgrade_to_ask_cascades_to_auto_child_and_blocks_raise() -> TestResult {
    let hub = TestHub::with_mock("perm-ceil").await?;
    let m = &hub.manager;
    let parent = m.create_session(parent_params("父")).await?;
    let child = m
        .create_child_session(child_params("child-perm", &parent.id))
        .await?;

    let updated_parent = m.set_permission(&parent.id, PermissionMode::Ask).await?;
    assert_eq!(updated_parent.permission, PermissionMode::Ask);
    assert_eq!(
        m.get_session(&child.id).await?.permission,
        PermissionMode::Ask
    );
    assert_eq!(
        hub.store
            .get_session(&child.id)
            .await?
            .map(|s| s.permission),
        Some(PermissionMode::Ask)
    );
    assert!(matches!(
        m.set_permission(&child.id, PermissionMode::Auto).await,
        Err(SessionError::InvalidInput(_))
    ));
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn downgrade_failure_detaches_driver_and_settles_active_collab_turn() -> TestResult {
    let hub = TestHub::with_mock("perm-settle").await?;
    let m = &hub.manager;
    let parent = m.create_session(parent_params("父")).await?;
    let child = m
        .create_child_session(child_params("child-settle", &parent.id))
        .await?;
    hub.store
        .upsert_collab_turn(&CollabTurn {
            turn_id: "ct-1".into(),
            parent_id: parent.id.clone(),
            child_id: child.id.clone(),
            round: 1,
            status: CollabTurnStatus::Running,
            start_seq: Some(1),
            end_seq: None,
            summary: None,
            error: None,
            handled_at: None,
            created_at: 1,
            finished_at: None,
        })
        .await?;
    let child_live = m.live_for(&child.id).await?;
    let seen = Arc::new(StdMutex::new(Vec::new()));
    {
        let mut st = child_live.inner.lock().await;
        st.driver = Some(Arc::new(PermDriver::new(true, Arc::clone(&seen))));
        st.session.status = SessionStatus::Running;
        st.session.process_alive = true;
        st.current_turn = Some(crate::sessions::telemetry::ActiveTurn::new(
            "ct-1".into(),
            TurnKind::Chat,
            &st.session,
            true,
            false,
        ));
    }

    m.set_permission(&parent.id, PermissionMode::Ask).await?;
    assert_eq!(
        m.get_session(&child.id).await?.permission,
        PermissionMode::Ask
    );
    {
        let st = child_live.inner.lock().await;
        assert!(st.driver.is_none());
        assert!(st.current_turn.is_none());
        assert_eq!(st.session.status, SessionStatus::Error);
        assert_eq!(st.consecutive_agent_exits, 1);
    }
    let turn = hub
        .store
        .get_collab_turn(&parent.id, &child.id, Some("ct-1"))
        .await?
        .ok_or("缺少协作轮次")?;
    assert_eq!(turn.status, CollabTurnStatus::Error);

    // resync_driver_permission_or_retire 将新装入驱动同步至已落盘 Ask。
    child_live.inner.lock().await.driver =
        Some(Arc::new(PermDriver::new(false, Arc::clone(&seen))));
    m.resync_driver_permission_or_retire(&child_live, PermissionMode::Ask)
        .await;
    assert_eq!(
        *crate::util::lock_unpoisoned(&seen),
        vec![PermissionMode::Ask]
    );
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn cascade_fallback_resyncs_driver_installed_before_or_during_commit() -> TestResult {
    let hub = TestHub::with_mock("perm-cascade-race").await?;
    let m = &hub.manager;
    let parent = m.create_session(parent_params("父")).await?;
    let child = m
        .create_child_session(child_params("child-race", &parent.id))
        .await?;
    let child_live = m.live_for(&child.id).await?;
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let live_for_hook = Arc::clone(&child_live);
    let seen_for_hook = Arc::clone(&seen);
    let injected = Arc::new(AtomicBool::new(false));
    let injected_hook = Arc::clone(&injected);

    let fail_started = Arc::new(tokio::sync::Notify::new());
    let fail_release = Arc::new(tokio::sync::Notify::new());
    let started_hook = Arc::clone(&fail_started);
    let release_hook = Arc::clone(&fail_release);

    // 父级先正常落盘 Ask；子会话首次热降级进入 `set_permission` 时暂停，待夹具锁住 `publish_lock`
    // 后放行拒收并摘除旧驱动，再在兜底落盘窗口内并发装入新的 Auto 驱动。
    struct GatePermDriver {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    #[async_trait::async_trait]
    impl DriverSession for GatePermDriver {
        async fn warm_up(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn send_turn(&self, _: TurnInput) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn steer(&self, _: &TurnInput) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn interrupt(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn compact(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn respond_approval(
            &self,
            _: &str,
            _: ApprovalDecision,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn respond_question(
            &self,
            _: &str,
            _: &[mesh_protocol::QuestionAnswer],
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn set_model(
            &self,
            _: &str,
            _: Option<&str>,
            _: bool,
            _: bool,
            _: Option<&str>,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn set_permission(&self, _: PermissionMode) -> Result<(), ProviderError> {
            self.started.notify_one();
            self.release.notified().await;
            Err(ProviderError::Process("refused".into()))
        }
        async fn process_status(&self) -> DriverProcessStatus {
            DriverProcessStatus {
                alive: true,
                pid: None,
            }
        }
        async fn stop(&self) -> Result<(), ProviderError> {
            Ok(())
        }
    }

    child_live.inner.lock().await.driver = Some(Arc::new(GatePermDriver {
        started: started_hook,
        release: release_hook,
    }));
    let mgr_task = Arc::clone(&hub.manager);
    let pid = parent.id.clone();
    let task =
        tokio::spawn(async move { mgr_task.set_permission(&pid, PermissionMode::Ask).await });

    tokio::time::timeout(std::time::Duration::from_secs(5), fail_started.notified())
        .await
        .map_err(|_| "等待子会话进入 set_permission 超时")?;
    let pub_guard = m.engine.publish_lock.lock().await;
    fail_release.notify_one();

    // 等待子会话摘除失败驱动并阻塞于兜底落盘的 `publish_lock`。
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if child_live.inner.lock().await.driver.is_none() {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            drop(pub_guard);
            return Err("等待子会话摘除失败驱动超时".into());
        }
        tokio::task::yield_now().await;
    }
    if !injected_hook.swap(true, Ordering::SeqCst) {
        let mut st = live_for_hook.inner.lock().await;
        st.driver_gen = st.driver_gen.saturating_add(1);
        st.driver = Some(Arc::new(PermDriver::new(false, seen_for_hook)));
    }
    drop(pub_guard);

    task.await.map_err(|e| e.to_string())??;
    assert_eq!(
        m.get_session(&child.id).await?.permission,
        PermissionMode::Ask
    );
    assert_eq!(
        *crate::util::lock_unpoisoned(&seen),
        vec![PermissionMode::Ask]
    );
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn resync_permission_retires_driver_after_retry_exhaustion() -> TestResult {
    let hub = TestHub::with_mock("perm-exhaust").await?;
    let m = &hub.manager;
    let s = m.create_session(parent_params("重试耗尽")).await?;
    let live = m.live_for(&s.id).await?;
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let hits = Arc::new(AtomicUsize::new(0));
    let live_clone = Arc::clone(&live);
    let hits_clone = Arc::clone(&hits);
    let churn_driver = Arc::new(PermDriver {
        fail: true,
        seen,
        on_set_permission: Some(Arc::new(move || {
            hits_clone.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut st) = live_clone.inner.try_lock() {
                st.driver_gen = st.driver_gen.saturating_add(1);
            }
        })),
    });
    {
        let mut st = live.inner.lock().await;
        st.driver = Some(churn_driver);
        st.session.status = SessionStatus::Running;
        st.session.process_alive = true;
        st.begin_test_turn("t-exhaust");
    }

    m.resync_driver_permission_or_retire(&live, PermissionMode::Ask)
        .await;
    assert_eq!(hits.load(Ordering::SeqCst), MAX_SYNC_RETRIES + 1);
    let st = live.inner.lock().await;
    assert!(st.driver.is_none());
    assert!(st.current_turn.is_none());
    assert_eq!(st.session.status, SessionStatus::Error);
    drop(st);
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn cascade_fallback_commit_error_still_resyncs_drifted_driver() -> TestResult {
    let hub = TestHub::with_mock("perm-cascade-err-drift").await?;
    let m = &hub.manager;
    let parent = m.create_session(parent_params("父")).await?;
    let child = m
        .create_child_session(child_params("child-err-drift", &parent.id))
        .await?;
    let child_live = m.live_for(&child.id).await?;
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let fail_started = Arc::new(tokio::sync::Notify::new());
    let fail_release = Arc::new(tokio::sync::Notify::new());
    let started_hook = Arc::clone(&fail_started);
    let release_hook = Arc::clone(&fail_release);
    struct FailGateDriver {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    #[async_trait::async_trait]
    impl DriverSession for FailGateDriver {
        async fn warm_up(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn send_turn(&self, _: TurnInput) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn steer(&self, _: &TurnInput) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn interrupt(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn compact(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn respond_approval(
            &self,
            _: &str,
            _: ApprovalDecision,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn respond_question(
            &self,
            _: &str,
            _: &[mesh_protocol::QuestionAnswer],
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn set_model(
            &self,
            _: &str,
            _: Option<&str>,
            _: bool,
            _: bool,
            _: Option<&str>,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn set_permission(&self, _: PermissionMode) -> Result<(), ProviderError> {
            self.started.notify_one();
            self.release.notified().await;
            Err(ProviderError::Process("refused".into()))
        }
        async fn process_status(&self) -> DriverProcessStatus {
            DriverProcessStatus {
                alive: true,
                pid: None,
            }
        }
        async fn stop(&self) -> Result<(), ProviderError> {
            Ok(())
        }
    }

    {
        let mut st = child_live.inner.lock().await;
        st.driver = Some(Arc::new(FailGateDriver {
            started: started_hook,
            release: release_hook,
        }));
        // 触发兜底 `commit_session_update` 写 SQLite 时 i64 溢出失败。
        st.session.context_used = Some(u64::MAX);
    }
    let mgr_task = Arc::clone(&hub.manager);
    let pid = parent.id.clone();
    let task =
        tokio::spawn(async move { mgr_task.set_permission(&pid, PermissionMode::Ask).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), fail_started.notified())
        .await
        .map_err(|_| "等待子会话进入 set_permission 超时")?;
    let pub_guard = m.engine.publish_lock.lock().await;
    fail_release.notify_one();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if child_live.inner.lock().await.driver.is_none() {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            drop(pub_guard);
            return Err("等待子会话摘除失败驱动超时".into());
        }
        tokio::task::yield_now().await;
    }
    {
        let mut st = child_live.inner.lock().await;
        st.driver_gen = st.driver_gen.saturating_add(1);
        st.driver = Some(Arc::new(PermDriver::new(false, Arc::clone(&seen))));
    }
    drop(pub_guard);

    assert!(matches!(
        task.await.map_err(|e| e.to_string())?,
        Err(SessionError::Storage(_))
    ));
    assert_eq!(
        *crate::util::lock_unpoisoned(&seen),
        vec![PermissionMode::Ask]
    );
    m.shutdown_all().await;
    Ok(())
}
