//! 厂商驱动注册表：按 `ProviderKind` 统一查找、缓存与强制重探全部已接入 Agent。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mesh_protocol::{ProviderInfo, ProviderKind};
use tokio::sync::Mutex;

use crate::traits::SessionDriver;

/// 单厂商成功探测（可用且模型非空）的短缓存时长，避免多端连入频繁重复拉起 CLI。
const PROBE_CACHE_TTL: Duration = Duration::from_secs(60);

struct CachedProbe {
    at: Instant,
    info: ProviderInfo,
}

/// 会话驱动注册表（仅依赖抽象 `SessionDriver`，统一管理探测缓存与变更比对）。
#[derive(Default)]
pub struct ProviderRegistry {
    drivers: HashMap<ProviderKind, Arc<dyn SessionDriver>>,
    order: Vec<ProviderKind>,
    cache: Mutex<HashMap<ProviderKind, CachedProbe>>,
    last_snapshot: Mutex<Option<Vec<ProviderInfo>>>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册一个厂商会话驱动。
    pub fn register(&mut self, driver: Arc<dyn SessionDriver>) {
        let kind = driver.kind();
        if !self.drivers.contains_key(&kind) {
            self.order.push(kind);
        }
        self.drivers.insert(kind, driver);
    }

    /// 按厂商标识获取驱动。
    pub fn get(&self, kind: ProviderKind) -> Option<Arc<dyn SessionDriver>> {
        self.drivers.get(&kind).cloned()
    }

    /// 返回按注册顺序排列的全部已注册厂商标识（纯内存，不触发外部 CLI 探测）。
    pub fn registered_kinds(&self) -> Vec<ProviderKind> {
        self.order.clone()
    }

    /// 清除指定厂商的探测缓存（例如账号代理策略变更后强制下次按新出口探测）。
    pub async fn invalidate(&self, kind: ProviderKind) {
        self.cache.lock().await.remove(&kind);
    }

    /// 探测单个已注册厂商的可用性与模型列表（优先复用 60 秒有效缓存，避免建会话/切 Agent 每次阻塞起 CLI）。
    pub async fn probe_one(&self, kind: ProviderKind) -> Option<ProviderInfo> {
        self.probe_one_with_env(kind, &[]).await
    }

    /// 携带指定代理/隔离环境变量探测单个厂商。
    pub async fn probe_one_with_env(
        &self,
        kind: ProviderKind,
        extra_env: &[(String, String)],
    ) -> Option<ProviderInfo> {
        {
            let guard = self.cache.lock().await;
            if let Some(entry) = guard.get(&kind)
                && entry.at.elapsed() < PROBE_CACHE_TTL
            {
                return Some(entry.info.clone());
            }
        }
        let driver = self.drivers.get(&kind).cloned()?;
        let info = driver.probe_with_env(extra_env).await;
        let mut guard = self.cache.lock().await;
        if info.available && !info.models.is_empty() {
            guard.insert(
                kind,
                CachedProbe {
                    at: Instant::now(),
                    info: info.clone(),
                },
            );
        } else {
            guard.remove(&kind);
        }
        Some(info)
    }

    /// 并发探测全部已注册厂商的可用性与模型列表（命中 60 秒有效缓存时直接复用）。
    pub async fn probe_all(&self) -> Vec<ProviderInfo> {
        self.probe_with_policy(false, &HashMap::new(), &HashSet::new())
            .await
            .0
    }

    /// 跳过缓存强制并发重探全部厂商，返回最新列表以及是否相对上次快照发生变化。
    pub async fn refresh_all(&self) -> (Vec<ProviderInfo>, bool) {
        self.probe_with_policy(true, &HashMap::new(), &HashSet::new())
            .await
    }

    /// 按各厂商默认账号的出口代理环境并发探测全部厂商（若某厂商因防国内直连被阻止出口，则跳过直连探测）。
    pub async fn probe_all_with_env(
        &self,
        force_refresh: bool,
        env_by_provider: &HashMap<ProviderKind, Vec<(String, String)>>,
        blocked_providers: &HashSet<ProviderKind>,
    ) -> (Vec<ProviderInfo>, bool) {
        self.probe_with_policy(force_refresh, env_by_provider, blocked_providers)
            .await
    }

    async fn probe_with_policy(
        &self,
        force_refresh: bool,
        env_by_provider: &HashMap<ProviderKind, Vec<(String, String)>>,
        blocked_providers: &HashSet<ProviderKind>,
    ) -> (Vec<ProviderInfo>, bool) {
        let cached_hits: HashMap<ProviderKind, ProviderInfo> = if force_refresh {
            HashMap::new()
        } else {
            let guard = self.cache.lock().await;
            guard
                .iter()
                .filter(|(k, entry)| {
                    !blocked_providers.contains(k) && entry.at.elapsed() < PROBE_CACHE_TTL
                })
                .map(|(k, entry)| (*k, entry.info.clone()))
                .collect()
        };

        let mut tasks = tokio::task::JoinSet::new();
        let mut collected: Vec<(usize, ProviderInfo, bool)> = Vec::with_capacity(self.order.len());
        for (idx, kind) in self.order.iter().enumerate() {
            if blocked_providers.contains(kind) {
                collected.push((
                    idx,
                    ProviderInfo {
                        kind: *kind,
                        label: kind.as_str().to_owned(),
                        available: false,
                        version: None,
                        default_model: None,
                        models: Vec::new(),
                    },
                    true,
                ));
                continue;
            }
            if let Some(info) = cached_hits.get(kind) {
                collected.push((idx, info.clone(), false));
                continue;
            }
            if let Some(driver) = self.drivers.get(kind).cloned() {
                let extra_env = env_by_provider.get(kind).cloned().unwrap_or_default();
                tasks.spawn(async move { (idx, driver.probe_with_env(&extra_env).await, true) });
            }
        }
        while let Some(res) = tasks.join_next().await {
            if let Ok(item) = res {
                collected.push(item);
            }
        }
        collected.sort_by_key(|(idx, _, _)| *idx);

        {
            let mut guard = self.cache.lock().await;
            let now = Instant::now();
            for (_, info, freshly_probed) in &collected {
                if !freshly_probed {
                    continue;
                }
                // 仅在可用且成功获取到模型清单时写入缓存，避免 CLI 偶发超时将空模型锁死 60 秒。
                if info.available && !info.models.is_empty() {
                    guard.insert(
                        info.kind,
                        CachedProbe {
                            at: now,
                            info: info.clone(),
                        },
                    );
                } else {
                    guard.remove(&info.kind);
                }
            }
        }

        let providers: Vec<ProviderInfo> = collected.into_iter().map(|(_, info, _)| info).collect();
        let changed = {
            let mut last = self.last_snapshot.lock().await;
            let is_changed = last.as_ref().is_some_and(|prev| prev != &providers);
            *last = Some(providers.clone());
            is_changed
        };
        (providers, changed)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use mesh_protocol::ModelInfo;
    use tokio::sync::mpsc;

    use super::*;
    use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionLaunchSpec};

    struct CountingDriver {
        kind: ProviderKind,
        calls: Arc<AtomicUsize>,
        include_models: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl SessionDriver for CountingDriver {
        fn kind(&self) -> ProviderKind {
            self.kind
        }

        async fn probe(&self) -> ProviderInfo {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let models = if self.include_models.load(Ordering::SeqCst) {
                vec![ModelInfo {
                    id: format!("m-{n}"),
                    label: format!("Model {n}"),
                    efforts: Vec::new(),
                    default_effort: None,
                    supports_fast: false,
                    supports_thinking: false,
                    default_thinking: false,
                    supports_image: true,
                }]
            } else {
                Vec::new()
            };
            ProviderInfo {
                kind: self.kind,
                label: "Test".into(),
                available: true,
                version: Some(format!("v{n}")),
                default_model: models.first().map(|m| m.id.clone()),
                models,
            }
        }

        async fn open(
            &self,
            _spec: SessionLaunchSpec,
        ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError>
        {
            Err(ProviderError::Unsupported("test".into()))
        }
    }

    #[tokio::test]
    async fn empty_models_not_cached_and_refresh_bypasses_cache() {
        let calls = Arc::new(AtomicUsize::new(0));
        let include_models = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut reg = ProviderRegistry::new();
        reg.register(Arc::new(CountingDriver {
            kind: ProviderKind::Cursor,
            calls: Arc::clone(&calls),
            include_models: Arc::clone(&include_models),
        }));

        // 模型为空时不写缓存，下一次 probe_all 会重新探测
        let first = reg.probe_all().await;
        assert!(first[0].models.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        include_models.store(true, Ordering::SeqCst);
        let second = reg.probe_all().await;
        assert_eq!(second[0].models.len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 模型非空后命中缓存
        let third = reg.probe_all().await;
        assert_eq!(third[0].version.as_deref(), Some("v2"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // probe_one 与 probe_all 共享同一份缓存
        let single = reg.probe_one(ProviderKind::Cursor).await;
        assert_eq!(
            single.as_ref().and_then(|p| p.version.as_deref()),
            Some("v2")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // refresh_all 跳过缓存并感知变化
        let (refreshed, changed) = reg.refresh_all().await;
        assert!(changed);
        assert_eq!(refreshed[0].version.as_deref(), Some("v3"));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}
