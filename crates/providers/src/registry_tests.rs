//! `ProviderRegistry` 三道缓存防线单元测试（并发合并、瞬态保旧标 `stale`、磁盘冷启热加载）。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ModelInfo, QuotaBucket};
use tokio::sync::{Notify, mpsc};

use super::*;
use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionLaunchSpec};

struct CountingDriver {
    kind: ProviderKind,
    calls: Arc<AtomicUsize>,
    quota_calls: Arc<AtomicUsize>,
    include_models: Arc<AtomicBool>,
    available: Arc<AtomicBool>,
    quota_mode: Arc<std::sync::Mutex<QuotaMode>>,
    gate: Option<(Arc<Notify>, Arc<Notify>)>,
    quota_gate: Option<(Arc<Notify>, Arc<Notify>)>,
}

#[derive(Clone, Copy)]
enum QuotaMode {
    Ok(u8),
    Transient,
    LoggedOut,
}

impl CountingDriver {
    fn basic(kind: ProviderKind) -> Self {
        Self {
            kind,
            calls: Arc::new(AtomicUsize::new(0)),
            quota_calls: Arc::new(AtomicUsize::new(0)),
            include_models: Arc::new(AtomicBool::new(true)),
            available: Arc::new(AtomicBool::new(true)),
            quota_mode: Arc::new(std::sync::Mutex::new(QuotaMode::Ok(80))),
            gate: None,
            quota_gate: None,
        }
    }
}

#[async_trait]
impl SessionDriver for CountingDriver {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn probe(&self) -> ProviderInfo {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some((entered, release)) = &self.gate {
            entered.notify_one();
            release.notified().await;
        }
        let available = self.available.load(Ordering::SeqCst);
        let models = if available && self.include_models.load(Ordering::SeqCst) {
            vec![ModelInfo {
                id: format!("m-{n}"),
                label: format!("Model {n}"),
                efforts: Vec::new(),
                default_effort: None,
                supports_fast: false,
                supports_thinking: false,
                default_thinking: false,
                supports_image: true,
                context_tiers: Vec::new(),
                default_context_tier: None,
            }]
        } else {
            Vec::new()
        };
        ProviderInfo {
            kind: self.kind,
            label: "Test".into(),
            protocol: "Mock".into(),
            available,
            version: Some(format!("v{n}")),
            default_model: models.first().map(|m| m.id.clone()),
            models,
            native_steer: false,
            native_compact: false,
            auto_compact: crate::auto_compact::auto_compact_spec(self.kind),
            stale: None,
            checked_at: None,
        }
    }

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        self.quota_calls.fetch_add(1, Ordering::SeqCst);
        if let Some((entered, release)) = &self.quota_gate {
            entered.notify_one();
            release.notified().await;
        }
        let mode = self
            .quota_mode
            .lock()
            .map(|g| *g)
            .unwrap_or(QuotaMode::Transient);
        match mode {
            QuotaMode::Ok(rem) => ProviderQuotaSnapshot {
                logged_in: true,
                plan_label: Some("Pro".into()),
                buckets: vec![QuotaBucket {
                    id: Some("five_hour".into()),
                    scope: Some("global".into()),
                    window_duration_mins: Some(300),
                    label: "5 小时".into(),
                    remaining_percent: Some(rem),
                    resets_at: None,
                    detail: None,
                }],
                checked_at: None,
                stale: None,
                transient_failure: false,
                confirmed_logged_out: false,
            },
            QuotaMode::Transient => crate::quota::transient_quota_failure(),
            QuotaMode::LoggedOut => crate::quota::logged_out_quota(),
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
async fn empty_models_not_cached_and_refresh_bypasses_cache() {
    let driver = Arc::new(CountingDriver::basic(ProviderKind::Agy));
    driver.include_models.store(false, Ordering::SeqCst);
    let mut reg = ProviderRegistry::new();
    reg.register(Arc::clone(&driver) as Arc<dyn SessionDriver>);

    let first = reg.probe_all().await;
    assert!(first[0].models.is_empty());
    assert_eq!(driver.calls.load(Ordering::SeqCst), 1);

    driver.include_models.store(true, Ordering::SeqCst);
    let second = reg.probe_all().await;
    assert_eq!(second[0].models.len(), 1);
    assert_eq!(second[0].stale, None);
    assert!(second[0].checked_at.is_some());
    assert_eq!(driver.calls.load(Ordering::SeqCst), 2);

    let third = reg.probe_all().await;
    assert_eq!(third[0].version.as_deref(), Some("v2"));
    assert_eq!(driver.calls.load(Ordering::SeqCst), 2);

    let single = reg.probe_one(ProviderKind::Agy).await;
    assert_eq!(
        single.as_ref().and_then(|p| p.version.as_deref()),
        Some("v2")
    );
    assert_eq!(driver.calls.load(Ordering::SeqCst), 2);

    let (refreshed, changed) = reg.refresh_all().await;
    assert!(changed);
    assert_eq!(refreshed[0].version.as_deref(), Some("v3"));
    assert_eq!(driver.calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn inflight_model_and_quota_probes_are_coalesced() -> Result<(), String> {
    let m_entered = Arc::new(Notify::new());
    let m_release = Arc::new(Notify::new());
    let q_entered = Arc::new(Notify::new());
    let q_release = Arc::new(Notify::new());
    let mut d = CountingDriver::basic(ProviderKind::Codex);
    d.gate = Some((Arc::clone(&m_entered), Arc::clone(&m_release)));
    d.quota_gate = Some((Arc::clone(&q_entered), Arc::clone(&q_release)));
    let driver = Arc::new(d);

    let mut reg = ProviderRegistry::new();
    reg.register(Arc::clone(&driver) as Arc<dyn SessionDriver>);
    let reg = Arc::new(reg);

    let mut model_tasks = Vec::new();
    for _ in 0..4 {
        let r = Arc::clone(&reg);
        model_tasks.push(tokio::spawn(async move {
            r.probe_one(ProviderKind::Codex).await
        }));
    }
    tokio::time::timeout(Duration::from_secs(2), m_entered.notified())
        .await
        .map_err(|_| "模型探测未进入驱动".to_owned())?;
    m_release.notify_waiters();
    for task in model_tasks {
        let info = task.await.map_err(|e| e.to_string())?.ok_or("缺少厂商")?;
        assert_eq!(info.version.as_deref(), Some("v1"));
    }
    assert_eq!(driver.calls.load(Ordering::SeqCst), 1);

    let mut quota_tasks = Vec::new();
    for _ in 0..4 {
        let r = Arc::clone(&reg);
        quota_tasks.push(tokio::spawn(async move {
            r.probe_quotas(Some(ProviderKind::Codex)).await
        }));
    }
    tokio::time::timeout(Duration::from_secs(2), q_entered.notified())
        .await
        .map_err(|_| "额度探测未进入驱动".to_owned())?;
    q_release.notify_waiters();
    for task in quota_tasks {
        let list = task.await.map_err(|e| e.to_string())?;
        assert_eq!(list[0].1.buckets[0].remaining_percent, Some(80));
    }
    assert_eq!(driver.quota_calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn transient_failures_preserve_cached_models_and_quota_as_stale() -> Result<(), String> {
    let driver = Arc::new(CountingDriver::basic(ProviderKind::Claude));
    let mut reg = ProviderRegistry::new();
    reg.register(Arc::clone(&driver) as Arc<dyn SessionDriver>);

    let initial = reg.probe_all().await;
    assert_eq!(initial[0].models.len(), 1);
    let initial_checked = initial[0].checked_at;
    let q_init = reg.probe_quotas(Some(ProviderKind::Claude)).await;
    assert!(q_init[0].1.logged_in);
    assert_eq!(q_init[0].1.buckets[0].remaining_percent, Some(80));
    let q_checked = q_init[0].1.checked_at;

    // 瞬态空模型：保旧标 stale，绝不抹除旧模型清单。
    driver.include_models.store(false, Ordering::SeqCst);
    let (after_empty, _) = reg.refresh_all().await;
    assert_eq!(after_empty[0].models.len(), 1);
    assert_eq!(after_empty[0].stale, Some(true));
    assert_eq!(after_empty[0].checked_at, initial_checked);

    // 额度瞬态失败：绝不退化为 logged_in: false，保留旧桶并标 stale。
    if let Ok(mut g) = driver.quota_mode.lock() {
        *g = QuotaMode::Transient;
    }
    let q_stale = reg.probe_quotas(Some(ProviderKind::Claude)).await;
    assert!(q_stale[0].1.logged_in);
    assert_eq!(q_stale[0].1.stale, Some(true));
    assert_eq!(q_stale[0].1.checked_at, q_checked);
    assert_eq!(q_stale[0].1.buckets[0].remaining_percent, Some(80));

    // 明确登出：必须清除旧额度缓存。
    if let Ok(mut g) = driver.quota_mode.lock() {
        *g = QuotaMode::LoggedOut;
    }
    let q_out = reg.probe_quotas(Some(ProviderKind::Claude)).await;
    assert!(!q_out[0].1.logged_in);
    assert!(q_out[0].1.buckets.is_empty());
    assert_eq!(q_out[0].1.stale, None);

    // 明确不可用（如卸载 CLI）：必须清除旧模型缓存。
    driver.available.store(false, Ordering::SeqCst);
    let (after_unavail, _) = reg.refresh_all().await;
    assert!(!after_unavail[0].available);
    assert!(after_unavail[0].models.is_empty());
    assert_eq!(after_unavail[0].stale, None);
    Ok(())
}

#[tokio::test]
async fn disk_cache_warms_cold_start_and_refreshes_in_background() -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("mesh-reg-cache-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    // 第一实例：探测并原子写入 runtime/provider-cache.json。
    let d1 = Arc::new(CountingDriver::basic(ProviderKind::Agy));
    let mut reg1 = ProviderRegistry::with_cache_dir(dir.clone());
    reg1.register(Arc::clone(&d1) as Arc<dyn SessionDriver>);
    let first = reg1.probe_all().await;
    assert_eq!(first[0].version.as_deref(), Some("v1"));
    let q1 = reg1.probe_quotas(Some(ProviderKind::Agy)).await;
    assert!(q1[0].1.logged_in);

    // 第二实例（模拟 Hub 重启）：驱动挂起时首次读取仍秒出旧快照并标 stale，后台静默刷新完成。
    let m_entered = Arc::new(Notify::new());
    let m_release = Arc::new(Notify::new());
    let q_entered = Arc::new(Notify::new());
    let q_release = Arc::new(Notify::new());
    let mut d2_raw = CountingDriver::basic(ProviderKind::Agy);
    d2_raw.gate = Some((Arc::clone(&m_entered), Arc::clone(&m_release)));
    d2_raw.quota_gate = Some((Arc::clone(&q_entered), Arc::clone(&q_release)));
    if let Ok(mut g) = d2_raw.quota_mode.lock() {
        *g = QuotaMode::Ok(45);
    }
    let d2 = Arc::new(d2_raw);
    let mut reg2 = ProviderRegistry::with_cache_dir(dir.clone());
    reg2.register(Arc::clone(&d2) as Arc<dyn SessionDriver>);

    let warm_models = tokio::time::timeout(Duration::from_millis(500), reg2.probe_all())
        .await
        .map_err(|_| "冷启未秒出磁盘模型缓存".to_owned())?;
    assert_eq!(warm_models[0].version.as_deref(), Some("v1"));
    assert_eq!(warm_models[0].stale, Some(true));

    let warm_quotas = tokio::time::timeout(
        Duration::from_millis(500),
        reg2.probe_quotas(Some(ProviderKind::Agy)),
    )
    .await
    .map_err(|_| "冷启未秒出磁盘额度缓存".to_owned())?;
    assert!(warm_quotas[0].1.logged_in);
    assert_eq!(warm_quotas[0].1.stale, Some(true));
    assert_eq!(warm_quotas[0].1.buckets[0].remaining_percent, Some(80));

    tokio::time::timeout(Duration::from_secs(2), m_entered.notified())
        .await
        .map_err(|_| "后台未静默刷新模型".to_owned())?;
    tokio::time::timeout(Duration::from_secs(2), q_entered.notified())
        .await
        .map_err(|_| "后台未静默刷新额度".to_owned())?;
    m_release.notify_waiters();
    q_release.notify_waiters();

    // 并发合并会等到同一轮后台刷新完成并返回新鲜数据。
    let refreshed_models = reg2.probe_all().await;
    let refreshed_quotas = reg2.probe_quotas(Some(ProviderKind::Agy)).await;
    // 若刚才恰逢后台任务刚移除 inflight 但已更新缓存，均应为非 stale 或已触发刷新。
    if refreshed_models[0].stale == Some(true) {
        let (again, _) = reg2.refresh_all().await;
        assert_eq!(again[0].stale, None);
    }
    assert_eq!(refreshed_quotas[0].1.buckets[0].remaining_percent, Some(45));
    assert_eq!(refreshed_quotas[0].1.stale, None);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
