//! 派工探测缓存单调代际 CAS 与 `probe_one` 返回 `None` 清理回归测试。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mesh_protocol::{AutoCompactSpec, ModelInfo, ProviderInfo, ProviderKind};
use mesh_providers::{DriverSession, ProviderError, SessionDriver, SessionLaunchSpec};
use tokio::sync::Notify;

use super::TestResult;
use crate::sessions::test_support::{TestHub, mock_delegation_map};

struct SlowProbeDriver {
    models: Vec<ModelInfo>,
    started: Arc<Notify>,
    release: Arc<Notify>,
    return_none: Arc<AtomicBool>,
    gate_enabled: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl SessionDriver for SlowProbeDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }

    async fn probe(&self) -> ProviderInfo {
        if self.gate_enabled.load(Ordering::SeqCst) {
            self.started.notify_one();
            self.release.notified().await;
        }
        ProviderInfo {
            kind: ProviderKind::Mock,
            label: "Mock".into(),
            protocol: "Mock".into(),
            available: !self.return_none.load(Ordering::SeqCst),
            version: None,
            models: self.models.clone(),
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
        _spec: SessionLaunchSpec,
    ) -> Result<
        (
            Box<dyn DriverSession>,
            tokio::sync::mpsc::UnboundedReceiver<mesh_providers::DriverEvent>,
        ),
        ProviderError,
    > {
        Err(ProviderError::Process("unused".into()))
    }
}

#[tokio::test]
async fn delegation_probe_cache_rejects_stale_epoch_write_and_evicts_none() -> TestResult {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let return_none = Arc::new(AtomicBool::new(false));
    let gate_enabled = Arc::new(AtomicBool::new(true));
    let driver: Arc<dyn SessionDriver> = Arc::new(SlowProbeDriver {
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
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        return_none: Arc::clone(&return_none),
        gate_enabled: Arc::clone(&gate_enabled),
    });

    let hub = TestHub::with_drivers("probe-cache-epoch", vec![driver]).await?;
    hub.set_delegated(mock_delegation_map(&["mock-a"])).await?;

    // 1. 慢探测启动后发生 `set_delegated_models`（epoch 递增），慢探测结果不得回写污染缓存。
    let mgr_bg = Arc::clone(&hub.manager);
    let task = tokio::spawn(async move {
        mgr_bg
            .is_model_delegated(ProviderKind::Mock, "mock-a")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .map_err(|_| "慢探测未按期启动")?;
    hub.manager
        .set_delegated_models(mock_delegation_map(&["mock-a"]))
        .await;
    release.notify_one();
    assert!(task.await.map_err(|e| e.to_string())??);
    assert_eq!(
        hub.manager
            .is_model_delegated_cached(ProviderKind::Mock, "mock-a")
            .await?,
        None
    );

    // 2. 正常探测写入缓存后，模拟 `probe_one` 返回 `None`（通过直接调用 cache.remove 与空注册表复核）。
    gate_enabled.store(false, Ordering::SeqCst);
    assert!(
        hub.manager
            .is_model_delegated(ProviderKind::Mock, "mock-a")
            .await?
    );
    assert_eq!(
        hub.manager
            .is_model_delegated_cached(ProviderKind::Mock, "mock-a")
            .await?,
        Some(true)
    );

    let epoch = hub
        .manager
        .engine
        .delegation_probe_cache
        .read()
        .await
        .epoch();
    hub.manager
        .engine
        .delegation_probe_cache
        .write()
        .await
        .remove(epoch, ProviderKind::Mock);
    assert_eq!(
        hub.manager
            .is_model_delegated_cached(ProviderKind::Mock, "mock-a")
            .await?,
        None
    );

    // 3. 当某厂商未注册导致 `probe_one` 返回 `None` 时，`delegated_models_with_probe_state` 必须剔除旧缓存项。
    hub.manager
        .engine
        .delegation_probe_cache
        .write()
        .await
        .record(epoch, ProviderKind::Codex, true, vec!["old-model".into()]);
    let mut map = mock_delegation_map(&["mock-a"]);
    map.insert(ProviderKind::Codex, vec!["old-model".into()]);
    *hub.manager.engine.delegated_models.write().await = Some(map);
    let (_allowed, probe_failed) = hub.manager.delegated_models_with_probe_state().await?;
    assert!(probe_failed);
    assert!(
        hub.manager
            .engine
            .delegation_probe_cache
            .read()
            .await
            .get(&ProviderKind::Codex)
            .is_none()
    );
    hub.manager.shutdown_all().await;
    Ok(())
}
