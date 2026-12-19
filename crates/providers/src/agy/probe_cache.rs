//! Antigravity (`agy`) 实例级二进制指纹探测缓存与 60 秒失败冷却。
//!
//! 仅缓存有效且非空的模型探测结果并施以有界 TTL（不超过 `ProviderRegistry` 周期），
//! 失败时进入冷却期防止 1GB 单文件自解压风暴；短命令执行与禁自动更新统一复用 `crate::process`。

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use mesh_protocol::ModelInfo;
use tokio::sync::Mutex;

use crate::acp::AcpModel;

pub(super) const CACHE_TTL: Duration = Duration::from_secs(60);
pub(super) const FAILURE_COOLDOWN: Duration = Duration::from_secs(60);
pub(super) const AGY_DISABLE_AUTO_UPDATE_KEY: &str = "AGY_CLI_DISABLE_AUTO_UPDATE";
pub(super) const AGY_DISABLE_AUTO_UPDATE_VAL: &str = "true";

/// 供常驻 `agy acp` 注入的环境变量列表。
pub(super) fn agy_launch_env() -> Vec<(String, String)> {
    vec![(
        AGY_DISABLE_AUTO_UPDATE_KEY.to_owned(),
        AGY_DISABLE_AUTO_UPDATE_VAL.to_owned(),
    )]
}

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

#[derive(Default)]
struct CacheInner {
    /// 仅在 `clear()` 时递增，隔离跨强制刷新的旧探测回写。
    clear_epoch: u64,
    /// 按指纹维护的单调探测代号，避免不同指纹并发探测彼此误作废。
    probe_epochs: HashMap<BinaryFingerprint, u64>,
    entries: HashMap<BinaryFingerprint, (Instant, CachedProbe)>,
    failures: HashMap<BinaryFingerprint, Instant>,
}

/// 实例级二进制指纹缓存与失败冷却管理器（挂在 `AgyAdapter` 实例上，零全局静态态）。
#[derive(Default)]
pub(super) struct ProbeCache {
    inner: Mutex<CacheInner>,
}

impl ProbeCache {
    /// 清空全部指纹缓存与失败冷却（供强制刷新穿透）。
    pub(super) async fn clear(&self) {
        let mut guard = self.inner.lock().await;
        guard.clear_epoch = guard.clear_epoch.wrapping_add(1);
        guard.probe_epochs.clear();
        guard.entries.clear();
        guard.failures.clear();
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
        self.get_or_probe_with_clock(fingerprint, Instant::now, probe_fn)
            .await
    }

    /// 带时钟注入的可测版本：读取前与探测完成后各采一次时钟，避免探测耗时吞噬 TTL。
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
        let before = now_fn();
        let (clear_epoch, probe_epoch) = {
            let mut guard = self.inner.lock().await;
            prune_expired(&mut guard, before);
            if let Some((_, cached)) = guard.entries.get(fingerprint) {
                return cached.clone();
            }
            if guard.failures.contains_key(fingerprint) {
                return CachedProbe::default();
            }
            let clear_epoch = guard.clear_epoch;
            let slot = guard.probe_epochs.entry(fingerprint.clone()).or_insert(0);
            *slot = slot.wrapping_add(1);
            (clear_epoch, *slot)
        };
        let result = probe_fn().await;
        let finished_at = now_fn();
        let mut guard = self.inner.lock().await;
        if guard.clear_epoch != clear_epoch
            || guard.probe_epochs.get(fingerprint).copied() != Some(probe_epoch)
        {
            return result;
        }
        prune_expired(&mut guard, finished_at);
        if result.is_usable() {
            guard.failures.remove(fingerprint);
            guard
                .entries
                .insert(fingerprint.clone(), (finished_at, result.clone()));
        } else if !guard.entries.contains_key(fingerprint) {
            guard.failures.insert(fingerprint.clone(), finished_at);
        }
        result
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
        self.get_or_probe_with_clock(fingerprint, || now, probe_fn)
            .await
    }
}

fn prune_expired(inner: &mut CacheInner, now: Instant) {
    inner
        .entries
        .retain(|_, (cached_at, _)| now.saturating_duration_since(*cached_at) < CACHE_TTL);
    inner
        .failures
        .retain(|_, failed_at| now.saturating_duration_since(*failed_at) < FAILURE_COOLDOWN);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn usable_probe(version: &str) -> CachedProbe {
        CachedProbe {
            version: Some(version.into()),
            models: vec![ModelInfo {
                id: "gemini-4-neon".into(),
                label: "Gemini 4 Neon".into(),
                efforts: vec!["high".into()],
                default_effort: Some("high".into()),
                supports_fast: false,
                supports_thinking: false,
                default_thinking: false,
                supports_image: true,
                context_tiers: Vec::new(),
                default_context_tier: None,
            }],
            raw_models: vec![AcpModel {
                id: "gemini-4-neon-high".into(),
                name: "Gemini 4 Neon (High)".into(),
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

        // 仅有 version 但模型为空时绝不视为可用，进入失败冷却。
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

        // TTL 内相同指纹命中缓存。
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

        // 超过 TTL 后允许重新探测，不会永久锁死旧模型清单。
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

        // 文件大小或 mtime 变化立即触发重新探测。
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

        // 冷却期内直接短路，不再触发探测。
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

        // 超过 60 秒后允许重试并成功写入缓存。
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

    #[test]
    fn launch_env_disables_auto_update() {
        assert_eq!(
            agy_launch_env(),
            vec![("AGY_CLI_DISABLE_AUTO_UPDATE".to_owned(), "true".to_owned())]
        );
    }

    #[tokio::test]
    async fn timestamps_recorded_after_probe_prunes_expired_and_clear_bypasses_cooldown() {
        let cache = ProbeCache::default();
        let fp_old = BinaryFingerprint::new_for_test(PathBuf::from("/bin/agy-old"), 1, 1);
        let fp_new = BinaryFingerprint::new_for_test(PathBuf::from("/bin/agy-new"), 2, 2);
        let t0 = Instant::now();
        let clock = Arc::new(std::sync::Mutex::new(t0));

        // 模拟探测耗时 10 秒：写入时间戳应为完成时刻 t0+10s，因此在 t0+65s（距完成仅 55s）仍命中缓存。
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

        // 过期后写入新指纹应自动清理旧条目；clear() 应立即穿透失败冷却。
        let _ = cache
            .get_or_probe_with(&fp_new, t0 + Duration::from_secs(120), || async {
                CachedProbe::default()
            })
            .await;
        assert!(!cache.inner.lock().await.entries.contains_key(&fp_old));
        assert!(cache.inner.lock().await.failures.contains_key(&fp_new));
        cache.clear().await;
        assert!(cache.inner.lock().await.failures.is_empty());
    }

    #[tokio::test]
    async fn clear_during_inflight_probe_discards_stale_failure_cooldown() {
        let cache = Arc::new(ProbeCache::default());
        let fp = BinaryFingerprint::new_for_test(PathBuf::from("/bin/agy-race"), 3, 3);
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let task = tokio::spawn({
            let cache = Arc::clone(&cache);
            let fp = fp.clone();
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            async move {
                cache
                    .get_or_probe(&fp, move || async move {
                        started.notify_one();
                        release.notified().await;
                        CachedProbe::default()
                    })
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("探测启动");
        cache.clear().await;
        release.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("探测完成")
            .expect("无 panic");
        assert!(
            !cache.inner.lock().await.failures.contains_key(&fp),
            "clear() 之前的过期失败不得回写冷却表"
        );
    }

    #[tokio::test]
    async fn concurrent_probes_bump_epoch_so_older_failure_cannot_overwrite_newer_cache() {
        let cache = Arc::new(ProbeCache::default());
        let fp = BinaryFingerprint::new_for_test(PathBuf::from("/bin/agy-dual"), 4, 4);
        let a_started = Arc::new(tokio::sync::Notify::new());
        let a_release = Arc::new(tokio::sync::Notify::new());

        // 航班 A 先进入探测并挂起；随后航班 B 进入探测并成功返回；最后 A 以失败返回不得覆盖 B 或写冷却表。
        let task_a = tokio::spawn({
            let cache = Arc::clone(&cache);
            let fp = fp.clone();
            let a_started = Arc::clone(&a_started);
            let a_release = Arc::clone(&a_release);
            async move {
                cache
                    .get_or_probe(&fp, move || async move {
                        a_started.notify_one();
                        a_release.notified().await;
                        CachedProbe::default()
                    })
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), a_started.notified())
            .await
            .expect("A 启动");

        let res_b = cache
            .get_or_probe(&fp, || async { usable_probe("2.0.0") })
            .await;
        assert_eq!(res_b.version.as_deref(), Some("2.0.0"));

        a_release.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(2), task_a)
            .await
            .expect("A 完成")
            .expect("无 panic");
        let inner = cache.inner.lock().await;
        assert_eq!(
            inner
                .entries
                .get(&fp)
                .and_then(|(_, v)| v.version.as_deref()),
            Some("2.0.0")
        );
        assert!(
            !inner.failures.contains_key(&fp),
            "并发旧探测失败不得污染新探测后的失败冷却表"
        );
    }

    #[tokio::test]
    async fn concurrent_probes_for_distinct_fingerprints_do_not_cancel_each_other() {
        let cache = Arc::new(ProbeCache::default());
        let fp_a = BinaryFingerprint::new_for_test(PathBuf::from("/bin/agy-a"), 10, 10);
        let fp_b = BinaryFingerprint::new_for_test(PathBuf::from("/bin/agy-b"), 20, 20);
        let a_started = Arc::new(tokio::sync::Notify::new());
        let a_release = Arc::new(tokio::sync::Notify::new());

        let task_a = tokio::spawn({
            let cache = Arc::clone(&cache);
            let fp_a = fp_a.clone();
            let a_started = Arc::clone(&a_started);
            let a_release = Arc::clone(&a_release);
            async move {
                cache
                    .get_or_probe(&fp_a, move || async move {
                        a_started.notify_one();
                        a_release.notified().await;
                        usable_probe("1.0.0")
                    })
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), a_started.notified())
            .await
            .expect("A 启动");
        let res_b = cache
            .get_or_probe(&fp_b, || async { usable_probe("2.0.0") })
            .await;
        assert_eq!(res_b.version.as_deref(), Some("2.0.0"));
        a_release.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(2), task_a)
            .await
            .expect("A 完成")
            .expect("无 panic");
        let inner = cache.inner.lock().await;
        assert_eq!(
            inner
                .entries
                .get(&fp_a)
                .and_then(|(_, v)| v.version.as_deref()),
            Some("1.0.0")
        );
        assert_eq!(
            inner
                .entries
                .get(&fp_b)
                .and_then(|(_, v)| v.version.as_deref()),
            Some("2.0.0")
        );
    }
}
