//! `mesh-providers` 关键安全与资源回收回归集成测试（BUG-944 / BUG-963）。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ModelInfo, ProviderInfo, ProviderKind};
use mesh_providers::{
    DriverEvent, DriverSession, ProviderError, ProviderQuotaSnapshot, ProviderRegistry,
    SessionDriver, SessionLaunchSpec, auto_compact_spec,
};
use tokio::sync::{Notify, mpsc};

struct GatedTestDriver {
    kind: ProviderKind,
    model_entered: Arc<Notify>,
    model_release: Arc<Notify>,
    quota_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl SessionDriver for GatedTestDriver {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn probe(&self) -> ProviderInfo {
        let wait = self.model_release.notified();
        tokio::pin!(wait);
        wait.as_mut().enable();
        self.model_entered.notify_one();
        wait.await;
        ProviderInfo {
            kind: self.kind,
            label: "Gated".into(),
            protocol: "Test".into(),
            available: true,
            version: Some("v1".into()),
            default_model: Some("m1".into()),
            models: vec![ModelInfo {
                id: "m1".into(),
                label: "M1".into(),
                efforts: Vec::new(),
                default_effort: None,
                supports_fast: false,
                supports_thinking: false,
                default_thinking: false,
                supports_image: false,
                context_tiers: Vec::new(),
                default_context_tier: None,
            }],
            native_steer: false,
            native_compact: false,
            auto_compact: auto_compact_spec(self.kind),
            stale: None,
            checked_at: None,
        }
    }

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        self.quota_calls.fetch_add(1, Ordering::SeqCst);
        ProviderQuotaSnapshot {
            logged_in: true,
            plan_label: Some("Pro".into()),
            ..Default::default()
        }
    }

    async fn open(
        &self,
        _spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        Err(ProviderError::Unsupported("test".into()))
    }
}

#[tokio::test]
async fn dropping_provider_registry_cancels_background_refresh_and_skips_disk_write() {
    let dir = std::env::temp_dir().join(format!("mesh-reg-drop-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp dir");

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let quota_calls = Arc::new(AtomicUsize::new(0));
    let driver = Arc::new(GatedTestDriver {
        kind: ProviderKind::Codex,
        model_entered: Arc::clone(&entered),
        model_release: Arc::clone(&release),
        quota_calls: Arc::clone(&quota_calls),
    });

    let mut registry = ProviderRegistry::with_cache_dir(dir.clone());
    registry.register(driver);
    registry.spawn_background_refresh();

    // 等待后台刷新真正进入模型探测，然后直接丢弃注册表并放行门闩。
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("后台刷新应进入 probe()");
    drop(registry);
    release.notify_waiters();

    // 让出多次调度周期验证已中止任务不再推进额度探测或写入磁盘缓存。
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        quota_calls.load(Ordering::SeqCst),
        0,
        "注册表 drop 后后台刷新不得继续发起额度探测"
    );
    assert!(
        !dir.join("runtime/provider-cache.json").exists(),
        "注册表 drop 后后台任务绝不得继续写盘 runtime/provider-cache.json"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn provider_registry_disk_cache_enforces_0700_dir_and_refuses_symlink_dir() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let base = std::env::temp_dir().join(format!("mesh-reg-perm-it-{}", uuid::Uuid::new_v4()));
    let outside = std::env::temp_dir().join(format!("mesh-reg-out-it-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&base).expect("create base");
    std::fs::create_dir_all(&outside).expect("create outside");

    // 1. 正常注册表落盘：runtime 目录必须为 0o700，缓存文件为 0o600。
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let driver = Arc::new(GatedTestDriver {
        kind: ProviderKind::Agy,
        model_entered: Arc::clone(&entered),
        model_release: Arc::clone(&release),
        quota_calls: Arc::new(AtomicUsize::new(0)),
    });
    let mut reg = ProviderRegistry::with_cache_dir(base.clone());
    reg.register(driver);
    let probe_task = tokio::spawn(async move {
        let info = reg.probe_all().await;
        reg.flush_persist().await;
        info
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("probe entered");
    release.notify_waiters();
    let info = probe_task.await.expect("probe join");
    assert_eq!(info.len(), 1);
    let runtime_mode = std::fs::symlink_metadata(base.join("runtime"))
        .expect("runtime meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(runtime_mode, 0o700, "runtime 目录必须为 0o700");

    // 2. runtime 指向外部目录的符号链接时，注册表不得越界写盘到外部目录。
    let sym_base = std::env::temp_dir().join(format!("mesh-reg-sym-it-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&sym_base).expect("create sym_base");
    symlink(&outside, sym_base.join("runtime")).expect("create runtime symlink");

    let entered2 = Arc::new(Notify::new());
    let release2 = Arc::new(Notify::new());
    let driver2 = Arc::new(GatedTestDriver {
        kind: ProviderKind::Agy,
        model_entered: Arc::clone(&entered2),
        model_release: Arc::clone(&release2),
        quota_calls: Arc::new(AtomicUsize::new(0)),
    });
    let mut sym_reg = ProviderRegistry::with_cache_dir(sym_base.clone());
    sym_reg.register(driver2);
    let sym_task = tokio::spawn(async move {
        let _ = sym_reg.probe_all().await;
        sym_reg.flush_persist().await;
    });
    tokio::time::timeout(Duration::from_secs(2), entered2.notified())
        .await
        .expect("sym probe entered");
    release2.notify_waiters();
    sym_task.await.expect("sym probe join");
    assert!(
        !outside.join("provider-cache.json").exists(),
        "符号链接 runtime 目录绝不能导致越界写盘"
    );

    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&sym_base);
    let _ = std::fs::remove_dir_all(&outside);
}
