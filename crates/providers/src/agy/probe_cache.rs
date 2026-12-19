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
    entries: HashMap<BinaryFingerprint, (Instant, CachedProbe)>,
    failures: HashMap<BinaryFingerprint, Instant>,
}

/// 实例级二进制指纹缓存与失败冷却管理器（挂在 `AgyAdapter` 实例上，零全局静态态）。
#[derive(Default)]
pub(super) struct ProbeCache {
    inner: Mutex<CacheInner>,
}

impl ProbeCache {
    /// 命中未过期指纹缓存直接返回；失败处于 60 秒冷却期内直接返回空；否则锁外执行探测后回写。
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
        {
            let guard = self.inner.lock().await;
            if let Some((cached_at, cached)) = guard.entries.get(fingerprint)
                && now.saturating_duration_since(*cached_at) < CACHE_TTL
            {
                return cached.clone();
            }
            if let Some(&failed_at) = guard.failures.get(fingerprint)
                && now.saturating_duration_since(failed_at) < FAILURE_COOLDOWN
            {
                return CachedProbe::default();
            }
        }
        let result = probe_fn().await;
        let mut guard = self.inner.lock().await;
        if result.is_usable() {
            guard.failures.remove(fingerprint);
            guard
                .entries
                .insert(fingerprint.clone(), (now, result.clone()));
        } else {
            guard.failures.insert(fingerprint.clone(), now);
        }
        result
    }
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
}
