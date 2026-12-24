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
