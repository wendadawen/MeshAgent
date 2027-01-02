//! 权限收口回归：已有驱动不误增 `driver_gen`、父查询 fail-closed、`cold_launching`/`has_pending_work` 钳制。

use std::sync::{Arc, Mutex as StdMutex};

use mesh_protocol::{
    ApprovalDecision, PermissionMode, ProviderKind, QueuedMessage, SessionStatus, TurnKind,
};
use mesh_providers::{DriverProcessStatus, DriverSession, ProviderError, SessionDriver, TurnInput};

use super::drift_tests::{NoopDriver, RecordingMockProvider};
use crate::sessions::records::CreateParams;
use crate::sessions::test_support::{TestHub, TestResult};
use crate::sessions::{CreateChildParams, SessionError};

struct GateRejectDriver {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl DriverSession for GateRejectDriver {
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

struct RecordPermDriver(Arc<StdMutex<Vec<PermissionMode>>>);

#[async_trait::async_trait]
impl DriverSession for RecordPermDriver {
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
        crate::util::lock_unpoisoned(&self.0).push(p);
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
async fn cascade_fallback_err_preserves_driver_gen_when_driver_is_present() -> TestResult {
    let hub = TestHub::with_mock("perm-keep-gen").await?;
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
            id: "child-keep-gen".into(),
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
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    {
        let mut st = child_live.inner.lock().await;
        st.driver = Some(Arc::new(GateRejectDriver {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        }));
        st.session.context_used = Some(u64::MAX);
    }
    let mgr_bg = Arc::clone(&hub.manager);
    let pid = parent.id.clone();
    let task = tokio::spawn(async move { mgr_bg.set_permission(&pid, PermissionMode::Ask).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .map_err(|_| "等待子会话进入 set_permission 超时")?;
    let pub_guard = m.engine.publish_lock.lock().await;
    release.notify_one();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if child_live.inner.lock().await.driver.is_none() {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            drop(pub_guard);
            return Err("等待摘除旧驱动超时".into());
        }
        tokio::task::yield_now().await;
    }
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let injected_gen = {
        let mut st = child_live.inner.lock().await;
        st.driver_gen = st.driver_gen.saturating_add(1);
        st.driver = Some(Arc::new(RecordPermDriver(Arc::clone(&seen))));
        st.driver_gen
    };
    drop(pub_guard);
    assert!(matches!(
        task.await.map_err(|e| e.to_string())?,
        Err(SessionError::Storage(_))
    ));
    let st = child_live.inner.lock().await;
    assert_eq!(st.session.permission, PermissionMode::Ask);
    assert!(st.driver.is_some());
    assert_eq!(st.driver_gen, injected_gen);
    drop(st);
    assert_eq!(
        *crate::util::lock_unpoisoned(&seen),
        vec![PermissionMode::Ask]
    );
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn ensure_driver_fail_closed_and_clamps_cold_launch_and_pending_work() -> TestResult {
    let launch_perms = Arc::new(StdMutex::new(Vec::new()));
    let provider: Arc<dyn SessionDriver> = Arc::new(RecordingMockProvider {
        launch_perms: Arc::clone(&launch_perms),
    });
    let hub = TestHub::with_drivers("perm-fail-closed", vec![provider]).await?;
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
            permission: Some(PermissionMode::Ask),
        })
        .await?;
    let child = m
        .create_child_session(CreateChildParams {
            id: "child-fc".into(),
            parent_id: parent.id.clone(),
            title: "子".into(),
            provider: ProviderKind::Mock,
            model: "mock-a".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            permission: PermissionMode::Ask,
        })
        .await?;
    let child_live = m.live_for(&child.id).await?;

    // 1. cold_launching（虽有旧驱动但非 in_use）必须钳制为 Ask 并重建驱动。
    {
        let mut st = child_live.inner.lock().await;
        st.session.permission = PermissionMode::Auto;
        st.driver = Some(Arc::new(NoopDriver));
        st.current_turn = Some(crate::sessions::telemetry::ActiveTurn::new(
            "t-cold".into(),
            TurnKind::Chat,
            &st.session,
            false,
            true,
        ));
    }
    child_live.ensure_driver(&m.engine).await?;
    assert_eq!(
        *crate::util::lock_unpoisoned(&launch_perms),
        vec![PermissionMode::Ask]
    );
    assert_eq!(
        child_live.inner.lock().await.session.permission,
        PermissionMode::Ask
    );

    // 2. has_pending_work（Idle + 队列非空，非 in_use）同样必须钳制为 Ask 并重建驱动。
    {
        let mut st = child_live.inner.lock().await;
        st.current_turn = None;
        st.session.status = SessionStatus::Idle;
        st.session.permission = PermissionMode::Auto;
        st.queue.push_back(QueuedMessage {
            id: "q-1".into(),
            text: "待发".into(),
            images: Vec::new(),
            send_key: None,
        });
    }
    child_live.ensure_driver(&m.engine).await?;
    assert_eq!(
        *crate::util::lock_unpoisoned(&launch_perms),
        vec![PermissionMode::Ask, PermissionMode::Ask]
    );

    // 3. 父会话在存储中缺失（Ok(None)）时按 Ask 钳制，绝不以 Auto 拉起。
    {
        let mut st = child_live.inner.lock().await;
        st.queue.clear();
        st.take_driver();
        st.session.parent_id = Some("missing-parent".into());
        st.session.permission = PermissionMode::Auto;
    }
    child_live.ensure_driver(&m.engine).await?;
    assert_eq!(
        *crate::util::lock_unpoisoned(&launch_perms),
        vec![
            PermissionMode::Ask,
            PermissionMode::Ask,
            PermissionMode::Ask
        ]
    );

    // 4. 父会话查询报 SQLite 错误（Err）时直接返回 Err，绝不 fail-open 拉起 Auto 驱动。
    let err_dir = hub.work_dir.join("err-store");
    std::fs::create_dir_all(&err_dir).map_err(|e| e.to_string())?;
    let broken_store = crate::storage::SqliteStore::open(&err_dir).await?;
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect(&format!("sqlite://{}", err_dir.join("mesh.db").display()))
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query("DROP TABLE sessions")
        .execute(&pool)
        .await
        .map_err(|e| e.to_string())?;
    pool.close().await;
    let mut err_engine = m.engine.clone();
    err_engine.store = Arc::new(broken_store);
    {
        let mut st = child_live.inner.lock().await;
        st.take_driver();
        st.session.parent_id = Some(parent.id.clone());
        st.session.permission = PermissionMode::Auto;
    }
    assert!(matches!(
        child_live.ensure_driver(&err_engine).await,
        Err(SessionError::Storage(_))
    ));
    assert_eq!(crate::util::lock_unpoisoned(&launch_perms).len(), 3);
    m.shutdown_all().await;
    Ok(())
}
