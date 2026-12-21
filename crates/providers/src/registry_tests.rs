//! `ProviderRegistry` 三道缓存防线单元测试（并发合并、瞬态保旧标 `stale`、磁盘冷启热加载）。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::QuotaBucket;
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
            let wait = release.notified();
            tokio::pin!(wait);
            wait.as_mut().enable();
            entered.notify_one();
            wait.await;
        }
        let available = self.available.load(Ordering::SeqCst);
        let models = if available && self.include_models.load(Ordering::SeqCst) {
            let mut m =
                crate::test_support::test_model_info(&format!("m-{n}"), &format!("Model {n}"));
            m.supports_image = true;
            vec![m]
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
            let wait = release.notified();
            tokio::pin!(wait);
            wait.as_mut().enable();
            entered.notify_one();
            wait.await;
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
    reg1.flush_persist().await;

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

    // 并发调用在放行前挂载到同一轮后台刷新，放行后立即拿到新鲜数据且不重复拉起探测。
    let reg2 = Arc::new(reg2);
    let m_wait = tokio::spawn({
        let r = Arc::clone(&reg2);
        async move { r.probe_all().await }
    });
    let q_wait = tokio::spawn({
        let r = Arc::clone(&reg2);
        async move { r.probe_quotas(Some(ProviderKind::Agy)).await }
    });
    tokio::task::yield_now().await;
    m_release.notify_waiters();
    q_release.notify_waiters();
    let refreshed_models = m_wait.await.map_err(|e| e.to_string())?;
    let refreshed_quotas = q_wait.await.map_err(|e| e.to_string())?;
    assert_eq!(refreshed_models[0].stale, None);
    assert_eq!(refreshed_quotas[0].1.buckets[0].remaining_percent, Some(45));
    assert_eq!(refreshed_quotas[0].1.stale, None);
    assert_eq!(d2.calls.load(Ordering::SeqCst), 1);
    assert_eq!(d2.quota_calls.load(Ordering::SeqCst), 1);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

struct PanickingDriver {
    kind: ProviderKind,
    panic_next_model: AtomicBool,
    panic_next_quota: AtomicBool,
    invalidated: AtomicUsize,
}

#[async_trait]
impl SessionDriver for PanickingDriver {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    fn display_meta(&self) -> (&'static str, &'static str) {
        ("Custom Label", "Custom Proto")
    }

    async fn invalidate_probe_caches(&self) {
        self.invalidated.fetch_add(1, Ordering::SeqCst);
    }

    async fn probe(&self) -> ProviderInfo {
        if self.panic_next_model.swap(false, Ordering::SeqCst) {
            panic!("模拟模型探测任务崩溃");
        }
        ProviderInfo {
            kind: self.kind,
            label: "Custom Label".into(),
            protocol: "Custom Proto".into(),
            available: true,
            version: Some("v-recovered".into()),
            default_model: Some("m1".into()),
            models: vec![crate::test_support::test_model_info("m1", "M1")],
            native_steer: false,
            native_compact: false,
            auto_compact: crate::auto_compact::auto_compact_spec(self.kind),
            stale: None,
            checked_at: None,
        }
    }

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        if self.panic_next_quota.swap(false, Ordering::SeqCst) {
            panic!("模拟额度探测任务崩溃");
        }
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
async fn panic_in_probe_clears_inflight_guard_preserves_display_meta_and_recovers() {
    let driver = Arc::new(PanickingDriver {
        kind: ProviderKind::Agy,
        panic_next_model: AtomicBool::new(true),
        panic_next_quota: AtomicBool::new(true),
        invalidated: AtomicUsize::new(0),
    });
    let mut reg = ProviderRegistry::new();
    reg.register(Arc::clone(&driver) as Arc<dyn SessionDriver>);

    // 首次探测 panic 后，等待者拿到带真实 display_meta 的降级占位，且 RAII 守卫必须移除 inflight。
    let fallen = reg.probe_one(ProviderKind::Agy).await.expect("厂商存在");
    assert!(!fallen.available);
    assert_eq!(fallen.label, "Custom Label");
    assert_eq!(fallen.protocol, "Custom Proto");

    let q_fallen = reg.probe_quotas(Some(ProviderKind::Agy)).await;
    assert_eq!(q_fallen[0].1.stale, Some(true));

    // 后续重探绝不能被崩溃遗留的 inflight 锁死，且 refresh_all 须触发驱动缓存失效钩子。
    let (recovered, _) = reg.refresh_all().await;
    assert_eq!(driver.invalidated.load(Ordering::SeqCst), 1);
    assert!(recovered[0].available);
    assert_eq!(recovered[0].version.as_deref(), Some("v-recovered"));

    let q_recovered = reg.probe_quotas(Some(ProviderKind::Agy)).await;
    assert!(q_recovered[0].1.logged_in);
    assert_eq!(q_recovered[0].1.plan_label.as_deref(), Some("Pro"));
}

#[cfg(unix)]
#[tokio::test]
async fn disk_cache_file_uses_0600_permissions_on_unix() -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("mesh-reg-perm-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let driver = Arc::new(CountingDriver::basic(ProviderKind::Codex));
    let mut reg = ProviderRegistry::with_cache_dir(dir.clone());
    reg.register(driver as Arc<dyn SessionDriver>);
    let _ = reg.probe_all().await;
    reg.flush_persist().await;

    let path = crate::registry_cache::cache_file_path(&dir);
    let mode = std::fs::metadata(&path)
        .map_err(|e| e.to_string())?
        .permissions()
        .mode()
        & 0o777;
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(mode, 0o600, "磁盘缓存必须限制为 0o600 仅当前用户可读");
    Ok(())
}

#[tokio::test]
async fn stale_model_flight_does_not_overwrite_newer_cache_or_persist() {
    let mut cache = HashMap::new();
    let driver = CountingDriver::basic(ProviderKind::Codex);
    let mut fresh = driver.probe().await;
    fresh.version = Some("v-fresh".into());
    let (res_fresh, persist_fresh) = crate::registry_probe::apply_model_probe(
        &mut cache,
        ProviderKind::Codex,
        &driver,
        Ok(fresh),
        false,
    );
    assert!(persist_fresh);
    assert_eq!(res_fresh.version.as_deref(), Some("v-fresh"));

    // 旧航班（is_stale = true）即使携带旧版本或超时结果，也不得覆写缓存或触发写盘。
    let mut stale = driver.probe().await;
    stale.version = Some("v-stale".into());
    let (_, persist_stale) = crate::registry_probe::apply_model_probe(
        &mut cache,
        ProviderKind::Codex,
        &driver,
        Ok(stale),
        true,
    );
    assert!(!persist_stale);
    assert_eq!(
        cache
            .get(&ProviderKind::Codex)
            .and_then(|e| e.info.version.as_deref()),
        Some("v-fresh")
    );
    assert_eq!(
        cache.get(&ProviderKind::Codex).and_then(|e| e.info.stale),
        None
    );

    // 过期额度航班同样不得覆写最新额度缓存或触发写盘。
    let mut qcache = HashMap::new();
    let fresh_q = ProviderQuotaSnapshot {
        logged_in: true,
        plan_label: Some("fresh".into()),
        ..Default::default()
    };
    let (_, q_persist) = crate::registry_probe::apply_quota_probe(
        &mut qcache,
        ProviderKind::Agy,
        Ok(fresh_q),
        false,
    );
    assert!(q_persist);
    let stale_q = ProviderQuotaSnapshot {
        logged_in: true,
        plan_label: Some("stale".into()),
        ..Default::default()
    };
    let (_, stale_persist) =
        crate::registry_probe::apply_quota_probe(&mut qcache, ProviderKind::Agy, Ok(stale_q), true);
    assert!(!stale_persist);
    assert_eq!(
        qcache
            .get(&ProviderKind::Agy)
            .and_then(|e| e.snapshot.plan_label.as_deref()),
        Some("fresh")
    );
}

#[tokio::test]
async fn failed_persist_keeps_seq_and_flush_persist_retries() -> Result<(), String> {
    let base = std::env::temp_dir().join(format!("mesh-reg-retry-{}", uuid::Uuid::new_v4()));
    let blocker = base.join("runtime");
    std::fs::create_dir_all(&blocker).map_err(|e| e.to_string())?;
    let cache_file = crate::registry_cache::cache_file_path(&base);
    // 将目标缓存路径预先占为目录，使原子 rename 必然失败。
    std::fs::create_dir_all(&cache_file).map_err(|e| e.to_string())?;

    let mut reg = ProviderRegistry::with_cache_dir(base.clone());
    reg.register(Arc::new(CountingDriver::basic(ProviderKind::Codex)) as Arc<dyn SessionDriver>);
    let _ = reg.probe_all().await;
    // 直接尝试写盘，失败后 persisted_seq 不得推进。
    reg.state.persist_cache(1).await;
    assert_eq!(
        *reg.state.persisted_seq.borrow(),
        0,
        "写盘失败不得推进 persisted_seq"
    );

    // 解除阻碍后调用 flush_persist() 应重试成功并推进 persisted_seq。
    std::fs::remove_dir(&cache_file).map_err(|e| e.to_string())?;
    reg.flush_persist().await;
    assert!(
        *reg.state.persisted_seq.borrow() >= 1,
        "flush_persist 应重试并推进 persisted_seq"
    );
    assert!(cache_file.is_file(), "重试后缓存文件应真实落盘");
    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}

#[tokio::test]
async fn probe_one_returns_expired_cache_immediately_and_refreshes_in_background()
-> Result<(), String> {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut raw = CountingDriver::basic(ProviderKind::Agy);
    raw.gate = Some((Arc::clone(&entered), Arc::clone(&release)));
    let driver = Arc::new(raw);
    let mut reg = ProviderRegistry::new();
    reg.register(Arc::clone(&driver) as Arc<dyn SessionDriver>);
    let first = tokio::spawn({
        let reg_gate = Arc::clone(&entered);
        let reg_rel = Arc::clone(&release);
        async move {
            let _ = tokio::time::timeout(Duration::from_secs(2), reg_gate.notified()).await;
            reg_rel.notify_waiters();
        }
    });
    let init = reg.probe_one(ProviderKind::Agy).await.ok_or("缺少厂商")?;
    first.await.map_err(|e| e.to_string())?;
    assert_eq!(init.version.as_deref(), Some("v1"));
    // 将内存缓存置为已过期：再次 probe_one 必须秒出旧缓存并在后台静默刷新，绝不阻塞调用方。
    if let Some(entry) = reg.state.cache.lock().await.get_mut(&ProviderKind::Agy) {
        entry.at = None;
    }
    let fast = tokio::time::timeout(Duration::from_millis(200), reg.probe_one(ProviderKind::Agy))
        .await
        .map_err(|_| "过期缓存 probe_one 阻塞等待了外部探测".to_owned())?
        .ok_or("缺少厂商")?;
    assert_eq!(fast.version.as_deref(), Some("v1"));
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .map_err(|_| "未触发后台静默刷新".to_owned())?;
    release.notify_waiters();
    let refreshed = reg.probe_all().await;
    assert_eq!(refreshed[0].version.as_deref(), Some("v2"));
    assert_eq!(driver.calls.load(Ordering::SeqCst), 2);
    Ok(())
}
