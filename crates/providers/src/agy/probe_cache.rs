//! Antigravity (`agy`) 实例级二进制指纹探测缓存与 60 秒失败冷却。
//!
//! 仅缓存有效且非空的模型探测结果并施以有界 TTL（不超过 `ProviderRegistry` 周期），
//! 失败时进入冷却期防止 1GB 单文件自解压风暴；短命令执行与禁自动更新统一复用 `crate::process`。

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use mesh_protocol::ModelInfo;

use crate::acp::AcpModel;
use crate::agy::epoch_cache::{CacheAction, EpochTtlCache};

pub(super) const CACHE_TTL: Duration = Duration::from_secs(60);
pub(super) const FAILURE_COOLDOWN: Duration = Duration::from_secs(60);

/// 可执行文件指纹：规范路径 + 文件大小 + 修改时间戳（纳秒）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct BinaryFingerprint {
    canonical_path: PathBuf,
    file_size: u64,
    mtime_nanos: u128,
}

impl BinaryFingerprint {
    pub(super) fn from_path(path: &Path) -> Option<Self> {
        let canonical_path = std::fs::canonicalize(path).ok()?;
        let meta = std::fs::metadata(&canonical_path).ok()?;
        let mtime_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Some(Self {
            canonical_path,
            file_size: meta.len(),
            mtime_nanos,
        })
    }

    #[cfg(test)]
    pub(super) fn new_for_test(canonical_path: PathBuf, file_size: u64, mtime_nanos: u128) -> Self {
        Self {
            canonical_path,
            file_size,
            mtime_nanos,
        }
    }
}

/// 探测成功后的版本与模型缓存项。
#[derive(Debug, Clone, Default)]
pub(super) struct CachedProbe {
    pub version: Option<String>,
    pub models: Vec<ModelInfo>,
    pub raw_models: Vec<AcpModel>,
}

impl CachedProbe {
    /// 仅当模型列表与原始 ACP 模型均非空时才允许写入缓存，防止半失败锁死空列表。
    pub(super) fn is_usable(&self) -> bool {
        !self.models.is_empty() && !self.raw_models.is_empty()
    }
}

fn classify_probe(result: &CachedProbe) -> CacheAction<CachedProbe> {
    if result.is_usable() {
        CacheAction::Store(result.clone())
    } else {
        CacheAction::Cooldown
    }
}

/// 实例级二进制指纹缓存与失败冷却管理器（挂在 `AgyAdapter` 实例上，零全局静态态）。
pub(super) struct ProbeCache {
    inner: EpochTtlCache<BinaryFingerprint, CachedProbe>,
}

impl Default for ProbeCache {
    fn default() -> Self {
        Self {
            inner: EpochTtlCache::new(CACHE_TTL, Some(FAILURE_COOLDOWN)),
        }
    }
}

impl ProbeCache {
    /// 清空全部指纹缓存与失败冷却（供强制刷新穿透）。
    pub(super) async fn clear(&self) {
        self.inner.clear().await;
    }

    /// 命中未过期指纹缓存直接返回；失败处于 60 秒冷却期内直接返回空；否则锁外执行探测后以完成时刻回写并清理过期条目。
    pub(super) async fn get_or_probe<F, Fut>(
        &self,
        fingerprint: &BinaryFingerprint,
        probe_fn: F,
    ) -> CachedProbe
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = CachedProbe>,
    {
        self.inner
            .get_or_fetch_with_clock(fingerprint, Instant::now, probe_fn, classify_probe)
            .await
    }

    #[cfg(test)]
    pub(super) async fn get_or_probe_with_clock<C, F, Fut>(
        &self,
        fingerprint: &BinaryFingerprint,
        now_fn: C,
        probe_fn: F,
    ) -> CachedProbe
    where
        C: Fn() -> Instant,
        F: FnOnce() -> Fut,
        Fut: Future<Output = CachedProbe>,
    {
        self.inner
            .get_or_fetch_with_clock(fingerprint, now_fn, probe_fn, classify_probe)
            .await
    }

    #[cfg(test)]
    pub(super) async fn get_or_probe_with<F, Fut>(
        &self,
        fingerprint: &BinaryFingerprint,
        now: Instant,
        probe_fn: F,
    ) -> CachedProbe
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = CachedProbe>,
    {
        self.inner
            .get_or_fetch_with(fingerprint, now, probe_fn, classify_probe)
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn usable_probe(version: &str) -> CachedProbe {
        let mut model = crate::test_support::test_model_info("model-alpha", "Model Alpha");
        model.efforts = vec!["high".into()];
        model.default_effort = Some("high".into());
        model.supports_image = true;
        CachedProbe {
            version: Some(version.into()),
            models: vec![model],
            raw_models: vec![AcpModel {
                id: "model-alpha-high".into(),
                name: "Model Alpha (High)".into(),
            }],
        }
    }

    #[tokio::test]
    async fn caches_with_bounded_ttl_and_rejects_empty_models() {
        let cache = ProbeCache::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp1 = BinaryFingerprint::new_for_test(PathBuf::from("/bin/agy"), 1024, 100);
        let fp2 = BinaryFingerprint::new_for_test(PathBuf::from("/bin/agy"), 2048, 200);
        let t0 = Instant::now();

        let partial = CachedProbe {
            version: Some("1.5.26".into()),
            ..Default::default()
        };
        assert!(!partial.is_usable());

        let first = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_probe_with(&fp1, t0, || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    usable_probe("1.5.26")
                })
                .await
        };
        assert_eq!(first.version.as_deref(), Some("1.5.26"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let second = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_probe_with(&fp1, t0 + Duration::from_secs(59), || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    CachedProbe::default()
                })
                .await
        };
        assert_eq!(second.version.as_deref(), Some("1.5.26"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let expired = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_probe_with(&fp1, t0 + Duration::from_secs(60), || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    usable_probe("1.5.27")
                })
                .await
        };
        assert_eq!(expired.version.as_deref(), Some("1.5.27"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        let upgraded = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_probe_with(&fp2, t0 + Duration::from_secs(61), || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    usable_probe("1.5.30")
                })
                .await
        };
        assert_eq!(upgraded.version.as_deref(), Some("1.5.30"));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn enforces_sixty_second_failure_cooldown() {
        let cache = ProbeCache::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = BinaryFingerprint::new_for_test(PathBuf::from("/bin/agy"), 1024, 100);
        let t0 = Instant::now();

        let failed = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_probe_with(&fp, t0, || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    CachedProbe {
                        version: Some("1.5.26".into()),
                        ..Default::default()
                    }
                })
                .await
        };
        assert!(!failed.is_usable());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let suppressed = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_probe_with(&fp, t0 + Duration::from_secs(59), || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    usable_probe("1.5.26")
                })
                .await
        };
        assert!(!suppressed.is_usable());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let recovered = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_probe_with(&fp, t0 + Duration::from_secs(60), || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    usable_probe("1.5.26")
                })
                .await
        };
        assert!(recovered.is_usable());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn timestamps_recorded_after_probe_prunes_expired_and_clear_bypasses_cooldown() {
        let cache = ProbeCache::default();
        let fp_old = BinaryFingerprint::new_for_test(PathBuf::from("/bin/agy-old"), 1, 1);
        let fp_new = BinaryFingerprint::new_for_test(PathBuf::from("/bin/agy-new"), 2, 2);
        let t0 = Instant::now();
        let clock = Arc::new(std::sync::Mutex::new(t0));

        let c1 = Arc::clone(&clock);
        let c2 = Arc::clone(&clock);
        let _ = cache
            .get_or_probe_with_clock(
                &fp_old,
                move || *c1.lock().unwrap(),
                move || async move {
                    *c2.lock().unwrap() = t0 + Duration::from_secs(10);
                    usable_probe("1.5.26")
                },
            )
            .await;

        let calls = Arc::new(AtomicUsize::new(0));
        let hit = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_probe_with(&fp_old, t0 + Duration::from_secs(65), || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    CachedProbe::default()
                })
                .await
        };
        assert!(hit.is_usable());
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let _ = cache
            .get_or_probe_with(&fp_new, t0 + Duration::from_secs(120), || async {
                CachedProbe::default()
            })
            .await;
        assert!(cache.inner.entry(&fp_old).await.is_none());
        assert!(cache.inner.has_cooldown(&fp_new).await);
        cache.clear().await;
        assert!(cache.inner.cooldowns_empty().await);
    }
}
