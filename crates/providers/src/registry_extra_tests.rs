//! `ProviderRegistry` 补充回归单测：过期缓存秒出、`probe_quotas` 穿透节流缓存与 `refresh_all` 不误废在途额度探测。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ProviderInfo, ProviderKind};
use tokio::sync::{Notify, mpsc};

use super::*;
use crate::test_support::test_model_info;
use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionLaunchSpec};

struct GatedQuotaDriver {
    kind: ProviderKind,
    model_calls: AtomicUsize,
    quota_calls: AtomicUsize,
    invalidations: AtomicUsize,
    model_gate: Option<(Arc<Notify>, Arc<Notify>)>,
    quota_gate: Option<(Arc<Notify>, Arc<Notify>)>,
}

#[async_trait]
impl SessionDriver for GatedQuotaDriver {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    fn display_meta(&self) -> (&'static str, &'static str) {
        ("Gated", "JSON-RPC")
    }

    async fn invalidate_probe_caches(&self) {
        self.invalidations.fetch_add(1, Ordering::SeqCst);
    }

    async fn probe(&self) -> ProviderInfo {
        let seq = self.model_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some((entered, release)) = &self.model_gate {
            entered.notify_waiters();
            release.notified().await;
        }
        let mut info =
            crate::session_kit::unavailable_provider_info(self.kind, "Gated", "JSON-RPC");
        info.available = true;
        info.version = Some(format!("v{seq}"));
        info.models = vec![test_model_info("m1", "M1")];
        info
    }

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        let seq = self.quota_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some((entered, release)) = &self.quota_gate {
            entered.notify_waiters();
            release.notified().await;
        }
        ProviderQuotaSnapshot {
            logged_in: true,
            plan_label: Some(format!("Plan-{seq}")),
            checked_at: Some(1_700_000_000_000 + seq as i64),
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
async fn probe_one_returns_expired_cache_immediately_and_refreshes_in_background()
-> Result<(), String> {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let driver = Arc::new(GatedQuotaDriver {
        kind: ProviderKind::Agy,
        model_calls: AtomicUsize::new(0),
        quota_calls: AtomicUsize::new(0),
        invalidations: AtomicUsize::new(0),
        model_gate: Some((Arc::clone(&entered), Arc::clone(&release))),
        quota_gate: None,
    });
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
    if let Some(entry) = reg.state.cache.lock().await.get_mut(&ProviderKind::Agy) {
        entry.at = None;
    }
    let fast = tokio::time::timeout(Duration::from_millis(200), reg.probe_one(ProviderKind::Agy))
        .await
        .map_err(|_| "过期缓存 probe_one 阻塞等待了外部探测".to_owned())?
        .ok_or("缺少厂商")?;
    assert_eq!(fast.version.as_deref(), Some("v1"));
    assert_eq!(
        fast.stale,
        Some(true),
        "过期缓存直出副本必须标记 stale=true"
    );
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .map_err(|_| "未触发后台静默刷新".to_owned())?;
    release.notify_waiters();
    let refreshed = reg.probe_all().await;
    assert_eq!(refreshed[0].version.as_deref(), Some("v2"));
    assert_eq!(driver.model_calls.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn refresh_all_does_not_discard_inflight_quota_probe_and_probe_quotas_invalidates_cache() {
    let q_entered = Arc::new(Notify::new());
    let q_release = Arc::new(Notify::new());
    let driver = Arc::new(GatedQuotaDriver {
        kind: ProviderKind::Codex,
        model_calls: AtomicUsize::new(0),
        quota_calls: AtomicUsize::new(0),
        invalidations: AtomicUsize::new(0),
        model_gate: None,
        quota_gate: Some((Arc::clone(&q_entered), Arc::clone(&q_release))),
    });
    let mut reg = ProviderRegistry::new();
    reg.register(Arc::clone(&driver) as Arc<dyn SessionDriver>);
    let reg = Arc::new(reg);

    // 启动在途 probe_quotas 并等待进入 probe_quota（此时已触发一次 invalidate_probe_caches）。
    let q_task = tokio::spawn({
        let reg = Arc::clone(&reg);
        async move { reg.probe_quotas(Some(ProviderKind::Codex)).await }
    });
    tokio::time::timeout(Duration::from_secs(2), q_entered.notified())
        .await
        .expect("进入额度探测");
    assert_eq!(driver.invalidations.load(Ordering::SeqCst), 1);

    // 并发执行 refresh_all：仅刷新模型航班，不得空增 quota_flight 导致在途额度结果被判 stale 丢弃。
    let (models, _) = reg.refresh_all().await;
    assert_eq!(models[0].version.as_deref(), Some("v1"));
    assert_eq!(driver.invalidations.load(Ordering::SeqCst), 2);

    q_release.notify_waiters();
    let quotas = tokio::time::timeout(Duration::from_secs(2), q_task)
        .await
        .expect("额度探测完成")
        .expect("join");
    assert_eq!(quotas[0].1.plan_label.as_deref(), Some("Plan-1"));
    assert_eq!(quotas[0].1.stale, None);
    let cached = reg.state.quota_cache.lock().await;
    assert_eq!(
        cached
            .get(&ProviderKind::Codex)
            .and_then(|c| c.snapshot.plan_label.as_deref()),
        Some("Plan-1"),
        "refresh_all 并发期间完成的额度探测必须正常写入 quota_cache"
    );
}

struct StableVersionDriver {
    kind: ProviderKind,
    version: std::sync::Mutex<String>,
    gate: std::sync::Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
}

#[async_trait]
impl SessionDriver for StableVersionDriver {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn probe(&self) -> ProviderInfo {
        let gate = self.gate.lock().ok().and_then(|mut g| g.take());
        if let Some((entered, release)) = gate {
            entered.notify_waiters();
            release.notified().await;
        }
        let ver = self
            .version
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "v1".into());
        let mut info = crate::session_kit::unavailable_provider_info(self.kind, "Stable", "RPC");
        info.available = true;
        info.version = Some(ver);
        info.models = vec![test_model_info("m1", "M1")];
        info
    }

    async fn open(
        &self,
        _spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        Err(ProviderError::Unsupported("test".into()))
    }
}

#[tokio::test]
async fn last_snapshot_ignores_checked_at_and_rejects_stale_concurrent_overwrite() {
    let driver = Arc::new(StableVersionDriver {
        kind: ProviderKind::Agy,
        version: std::sync::Mutex::new("v1".into()),
        gate: std::sync::Mutex::new(None),
    });
    let mut reg = ProviderRegistry::new();
    reg.register(Arc::clone(&driver) as Arc<dyn SessionDriver>);
    let reg = Arc::new(reg);

    // 首次建基线，第二次仅 checked_at 变化时 changed 必须为 false。
    let (_, changed_first) = reg.refresh_all().await;
    assert!(!changed_first);
    let (_, changed_same) = reg.refresh_all().await;
    assert!(!changed_same, "仅 checked_at 变化不得误报快照变更");

    // 较旧的并发刷新挂起返回 v1，期间较新的刷新已完成并写入 v2；旧探测归来后不得倒写 last_snapshot。
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *driver.gate.lock().unwrap() = Some((Arc::clone(&entered), Arc::clone(&release)));
    let stale_task = tokio::spawn({
        let reg = Arc::clone(&reg);
        async move { reg.refresh_all().await }
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("旧刷新进入探测");

    *driver.version.lock().unwrap() = "v2".into();
    let (newer, changed_v2) = reg.refresh_all().await;
    assert!(changed_v2);
    assert_eq!(newer[0].version.as_deref(), Some("v2"));

    *driver.version.lock().unwrap() = "v1".into();
    release.notify_waiters();
    let (_, stale_changed) = tokio::time::timeout(Duration::from_secs(2), stale_task)
        .await
        .expect("旧刷新完成")
        .expect("join");
    assert!(!stale_changed, "过期并发探测不得倒写快照或报告变更");

    // 再次以 v2 刷新应与 last_snapshot(v2) 一致，证明未被旧探测倒写回 v1。
    *driver.version.lock().unwrap() = "v2".into();
    let (_, changed_after) = reg.refresh_all().await;
    assert!(!changed_after, "last_snapshot 应仍为 v2");
}

#[tokio::test]
async fn concurrent_probe_all_does_not_advance_snapshot_seq_or_mask_refresh_change() {
    let driver = Arc::new(StableVersionDriver {
        kind: ProviderKind::Agy,
        version: std::sync::Mutex::new("v1".into()),
        gate: std::sync::Mutex::new(None),
    });
    let mut reg = ProviderRegistry::new();
    reg.register(Arc::clone(&driver) as Arc<dyn SessionDriver>);
    let reg = Arc::new(reg);

    // 首次 probe_all 仅以 seq=0 写入初始基线。
    let init = reg.probe_all().await;
    assert_eq!(init[0].version.as_deref(), Some("v1"));

    // 在途 refresh_all 挂起；期间并发 probe_all 命中新鲜缓存 v1 立即返回，不得推进 last.seq。
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *driver.gate.lock().unwrap() = Some((Arc::clone(&entered), Arc::clone(&release)));
    *driver.version.lock().unwrap() = "v2".into();
    let refresh_task = tokio::spawn({
        let reg = Arc::clone(&reg);
        async move { reg.refresh_all().await }
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("refresh_all 进入探测");

    let cached = reg.probe_all().await;
    assert_eq!(cached[0].version.as_deref(), Some("v1"));

    release.notify_waiters();
    let (fresh, changed) = tokio::time::timeout(Duration::from_secs(2), refresh_task)
        .await
        .expect("refresh_all 完成")
        .expect("join");
    assert_eq!(fresh[0].version.as_deref(), Some("v2"));
    assert!(
        changed,
        "并发 probe_all 不得推进 snapshot_seq 吞掉在途 refresh_all 的变更检测"
    );
}
