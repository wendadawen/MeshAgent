//! 权限漂移防线回归：写库失败阻断在途/后续 Auto 启动、重试耗尽回滚或退役已同步驱动。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use mesh_protocol::{
    ApprovalDecision, AutoCompactSpec, ModelInfo, PermissionMode, ProviderInfo, ProviderKind,
    SessionStatus,
};
use mesh_providers::{
    DriverEvent, DriverProcessStatus, DriverSession, ProviderError, SessionDriver,
    SessionLaunchSpec, TurnInput,
};
use tokio::sync::mpsc;

use super::*;
use crate::sessions::CreateChildParams;
use crate::sessions::records::CreateParams;
use crate::sessions::test_support::{TestHub, TestResult};

pub(super) struct NoopDriver;

#[async_trait::async_trait]
impl DriverSession for NoopDriver {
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
    async fn set_permission(&self, _: PermissionMode) -> Result<(), ProviderError> {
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

pub(super) struct RecordingMockProvider {
    pub(super) launch_perms: Arc<StdMutex<Vec<PermissionMode>>>,
}

#[async_trait::async_trait]
impl SessionDriver for RecordingMockProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }

    async fn probe(&self) -> ProviderInfo {
        ProviderInfo {
            kind: ProviderKind::Mock,
            label: "Mock".into(),
            protocol: "Mock".into(),
            available: true,
            version: None,
            models: vec![ModelInfo {
                id: "mock-a".into(),
                label: "Mock A".into(),
                efforts: Vec::new(),
                default_effort: None,
                supports_fast: false,
                supports_thinking: false,
                default_thinking: false,
                supports_image: false,
                context_tiers: Vec::new(),
                default_context_tier: None,
            }],
            default_model: Some("mock-a".into()),
            auto_compact: AutoCompactSpec::FixedDefault {
                default_label: "default".into(),
            },
            native_steer: false,
            native_compact: false,
            stale: None,
            checked_at: None,
        }
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        crate::util::lock_unpoisoned(&self.launch_perms).push(spec.permission);
        let (_tx, rx) = mpsc::unbounded_channel();
        Ok((Box::new(NoopDriver), rx))
    }
}

struct RejectAskDriver;

#[async_trait::async_trait]
impl DriverSession for RejectAskDriver {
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
    async fn set_permission(&self, _: PermissionMode) -> Result<(), ProviderError> {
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

#[tokio::test]
async fn cascade_fallback_commit_error_invalidates_inflight_auto_and_clamps_relaunch() -> TestResult
{
    let launch_perms = Arc::new(StdMutex::new(Vec::new()));
    let provider: Arc<dyn SessionDriver> = Arc::new(RecordingMockProvider {
        launch_perms: Arc::clone(&launch_perms),
    });
    let hub = TestHub::with_drivers("perm-clamp-relaunch", vec![provider]).await?;
    let m = &hub.manager;
    let parent = m
        .create_session(CreateParams {
            provider: ProviderKind::Mock,
            model: Some("mock-a".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            title: Some("父".into()),
            permission: Some(PermissionMode::Auto),
        })
        .await?;
    let child = m
        .create_child_session(CreateChildParams {
            id: "child-clamp".into(),
            parent_id: parent.id.clone(),
            title: "子".into(),
            provider: ProviderKind::Mock,
            model: "mock-a".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            permission: PermissionMode::Auto,
        })
        .await?;
    let child_live = m.live_for(&child.id).await?;
    let gen_before_fail = {
        let mut st = child_live.inner.lock().await;
        st.driver = Some(Arc::new(RejectAskDriver));
        // 触发兜底 `commit_session_update` 写 SQLite 时 i64 溢出失败。
        st.session.context_used = Some(u64::MAX);
        st.driver_gen
    };

    assert!(matches!(
        m.set_permission(&parent.id, PermissionMode::Ask).await,
        Err(SessionError::Storage(_))
    ));
    {
        let st = child_live.inner.lock().await;
        // 1. 内存权限收口为 Ask 且 driver_gen 超出 take_driver 后的代际（废止任何在途 Auto 冷启）。
        assert_eq!(st.session.permission, PermissionMode::Ask);
        assert!(st.driver_gen > gen_before_fail + 1);
        assert!(st.driver.is_none());
    }

    // 2. 后续重启拉起必须严格为 Ask；即使模拟冷重启从 DB 读出旧 Auto，父 Ask 钳制仍收口为 Ask。
    child_live.ensure_driver(&m.engine).await?;
    assert_eq!(
        *crate::util::lock_unpoisoned(&launch_perms),
        vec![PermissionMode::Ask]
    );
    {
        let mut st = child_live.inner.lock().await;
        st.take_driver();
        st.session.permission = PermissionMode::Auto;
    }
    child_live.ensure_driver(&m.engine).await?;
    assert_eq!(
        *crate::util::lock_unpoisoned(&launch_perms),
        vec![PermissionMode::Ask, PermissionMode::Ask]
    );
    m.shutdown_all().await;
    Ok(())
}

struct ExhaustPermDriver {
    target_hits: Arc<AtomicUsize>,
    seen: Arc<StdMutex<Vec<PermissionMode>>>,
    live: Arc<LiveSession>,
    fail_rollback: bool,
}

#[async_trait::async_trait]
impl DriverSession for ExhaustPermDriver {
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
        crate::util::lock_unpoisoned(&self.seen).push(p);
        if p == PermissionMode::Auto {
            let hit = self.target_hits.fetch_add(1, Ordering::SeqCst) + 1;
            // 前 MAX_SYNC_RETRIES 次递增代际迫使重同步，最后一次保留同代际以验证回滚/退役精确命中。
            if hit <= MAX_SYNC_RETRIES
                && let Ok(mut st) = self.live.inner.try_lock()
            {
                st.driver_gen = st.driver_gen.saturating_add(1);
            }
            return Ok(());
        }
        if self.fail_rollback {
            return Err(ProviderError::Process("rollback refused".into()));
        }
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

#[tokio::test]
async fn apply_permission_retry_exhaustion_rolls_back_or_retires_driver() -> TestResult {
    let hub = TestHub::with_mock("perm-exhaust-rollback").await?;
    let m = &hub.manager;
    let s = m
        .create_session(CreateParams {
            provider: ProviderKind::Mock,
            model: Some("mock-a".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            title: Some("重试回滚".into()),
            permission: Some(PermissionMode::Ask),
        })
        .await?;
    let live = m.live_for(&s.id).await?;

    // 1. 回滚成功：重试耗尽后已同步为 Auto 的驱动必须被回滚为 Ask。
    let seen_ok = Arc::new(StdMutex::new(Vec::new()));
    let hits_ok = Arc::new(AtomicUsize::new(0));
    live.inner.lock().await.driver = Some(Arc::new(ExhaustPermDriver {
        target_hits: Arc::clone(&hits_ok),
        seen: Arc::clone(&seen_ok),
        live: Arc::clone(&live),
        fail_rollback: false,
    }));
    assert!(matches!(
        m.set_permission(&s.id, PermissionMode::Auto).await,
        Err(SessionError::Provider(_))
    ));
    assert_eq!(hits_ok.load(Ordering::SeqCst), MAX_SYNC_RETRIES + 1);
    assert_eq!(
        crate::util::lock_unpoisoned(&seen_ok).last().copied(),
        Some(PermissionMode::Ask)
    );
    assert!(live.inner.lock().await.driver.is_some());
    assert_eq!(m.get_session(&s.id).await?.permission, PermissionMode::Ask);

    // 2. 回滚失败：立即摘除驱动、递增代际并失败收尾活跃回合。
    let seen_err = Arc::new(StdMutex::new(Vec::new()));
    let hits_err = Arc::new(AtomicUsize::new(0));
    let gen_before = {
        let mut st = live.inner.lock().await;
        st.driver = Some(Arc::new(ExhaustPermDriver {
            target_hits: Arc::clone(&hits_err),
            seen: Arc::clone(&seen_err),
            live: Arc::clone(&live),
            fail_rollback: true,
        }));
        st.session.status = SessionStatus::Running;
        st.session.process_alive = true;
        st.begin_test_turn("t-exhaust-retire");
        st.driver_gen
    };
    assert!(matches!(
        m.set_permission(&s.id, PermissionMode::Auto).await,
        Err(SessionError::Provider(_))
    ));
    assert_eq!(hits_err.load(Ordering::SeqCst), MAX_SYNC_RETRIES + 1);
    {
        let st = live.inner.lock().await;
        assert!(st.driver.is_none());
        assert!(st.current_turn.is_none());
        assert!(st.driver_gen > gen_before + MAX_SYNC_RETRIES as u64);
        assert_eq!(st.session.status, SessionStatus::Error);
    }
    m.shutdown_all().await;
    Ok(())
}
