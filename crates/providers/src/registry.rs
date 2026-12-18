//! 厂商驱动注册表：统一管理 in-flight 并发合并、瞬态失败保旧标 `stale` 与磁盘冷启热加载缓存。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mesh_protocol::{ProviderInfo, ProviderKind, ProviderQuota};
use tokio::sync::{Mutex, watch};

use crate::quota::now_epoch_ms;
use crate::registry_cache::{
    DiskProviderCache, cache_file_path, load_disk_cache, write_disk_cache_atomic,
};
use crate::traits::{ProviderQuotaSnapshot, SessionDriver};

/// 单厂商成功探测（可用且模型非空）的短缓存时长，避免多端连入频繁重复拉起 CLI。
const PROBE_CACHE_TTL: Duration = Duration::from_secs(60);
const MODEL_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const QUOTA_PROBE_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Clone)]
struct CachedProbe {
    at: Instant,
    checked_at: i64,
    disk_warm: bool,
    info: ProviderInfo,
}

#[derive(Clone)]
struct CachedQuota {
    checked_at: i64,
    disk_warm: bool,
    snapshot: ProviderQuotaSnapshot,
}

struct RegistryState {
    cache_path: Option<PathBuf>,
    write_lock: Mutex<()>,
    cache: Mutex<HashMap<ProviderKind, CachedProbe>>,
    quota_cache: Mutex<HashMap<ProviderKind, CachedQuota>>,
    inflight_models: Mutex<HashMap<ProviderKind, watch::Receiver<Option<ProviderInfo>>>>,
    inflight_quotas: Mutex<HashMap<ProviderKind, watch::Receiver<Option<ProviderQuotaSnapshot>>>>,
    last_snapshot: Mutex<Option<Vec<ProviderInfo>>>,
}

impl RegistryState {
    fn new(cache_dir: Option<PathBuf>) -> Self {
        let mut models = HashMap::new();
        let mut quotas = HashMap::new();
        let cache_path = cache_dir.map(|dir| cache_file_path(&dir));
        if let Some(path) = cache_path.as_deref() {
            let disk = load_disk_cache(path);
            let stale_at = Instant::now()
                .checked_sub(PROBE_CACHE_TTL)
                .unwrap_or_else(Instant::now);
            for (kind, (checked_at, mut info)) in disk.providers {
                if !info.available || info.models.is_empty() {
                    continue;
                }
                info.stale = Some(true);
                info.checked_at = Some(checked_at);
                models.insert(
                    kind,
                    CachedProbe {
                        at: stale_at,
                        checked_at,
                        disk_warm: true,
                        info,
                    },
                );
            }
            for (kind, (checked_at, quota)) in disk.quotas {
                if !quota.logged_in {
                    continue;
                }
                quotas.insert(
                    kind,
                    CachedQuota {
                        checked_at,
                        disk_warm: true,
                        snapshot: ProviderQuotaSnapshot {
                            logged_in: true,
                            plan_label: quota.plan_label,
                            buckets: quota.buckets,
                            checked_at: Some(checked_at),
                            stale: Some(true),
                            transient_failure: false,
                            confirmed_logged_out: false,
                        },
                    },
                );
            }
        }
        Self {
            cache_path,
            write_lock: Mutex::new(()),
            cache: Mutex::new(models),
            quota_cache: Mutex::new(quotas),
            inflight_models: Mutex::new(HashMap::new()),
            inflight_quotas: Mutex::new(HashMap::new()),
            last_snapshot: Mutex::new(None),
        }
    }

    async fn persist_cache(&self) {
        let Some(path) = self.cache_path.clone() else {
            return;
        };
        let _guard = self.write_lock.lock().await;
        let providers = {
            let cache = self.cache.lock().await;
            cache
                .iter()
                .filter(|(_, entry)| entry.info.available && !entry.info.models.is_empty())
                .map(|(kind, entry)| {
                    let mut info = entry.info.clone();
                    info.stale = None;
                    info.checked_at = Some(entry.checked_at);
                    (*kind, (entry.checked_at, info))
                })
                .collect()
        };
        let quotas = {
            let cache = self.quota_cache.lock().await;
            cache
                .iter()
                .filter(|(_, entry)| entry.snapshot.logged_in)
                .map(|(kind, entry)| {
                    (
                        *kind,
                        (
                            entry.checked_at,
                            ProviderQuota {
                                provider: *kind,
                                logged_in: true,
                                plan_label: entry.snapshot.plan_label.clone(),
                                buckets: entry.snapshot.buckets.clone(),
                                checked_at: Some(entry.checked_at),
                                stale: None,
                            },
                        ),
                    )
                })
                .collect()
        };
        let disk = DiskProviderCache { providers, quotas };
        let path_for_log = path.clone();
        match tokio::task::spawn_blocking(move || write_disk_cache_atomic(&path, &disk)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::warn!(path = %path_for_log.display(), "写入厂商缓存失败: {err}");
            }
            Err(err) => {
                tracing::warn!(path = %path_for_log.display(), "厂商缓存落盘任务异常: {err}");
            }
        }
    }
}

/// 会话驱动注册表（仅依赖抽象 `SessionDriver`，统一管理三道缓存防线与变更比对）。
pub struct ProviderRegistry {
    drivers: HashMap<ProviderKind, Arc<dyn SessionDriver>>,
    order: Vec<ProviderKind>,
    state: Arc<RegistryState>,
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderRegistry {
    /// 纯内存模式创建注册表（默认单测与无需落盘场景使用）。
    pub fn new() -> Self {
        Self {
            drivers: HashMap::new(),
            order: Vec::new(),
            state: Arc::new(RegistryState::new(None)),
        }
    }

    /// 启用磁盘冷启热加载缓存（存储于 `data_dir/runtime/provider-cache.json`）。
    pub fn with_cache_dir(data_dir: PathBuf) -> Self {
        Self {
            drivers: HashMap::new(),
            order: Vec::new(),
            state: Arc::new(RegistryState::new(Some(data_dir))),
        }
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

    /// 后台静默刷新全部已注册厂商模型与额度（不阻塞启动路径）。
    pub fn spawn_background_refresh(&self) {
        for kind in &self.order {
            if let Some(driver) = self.drivers.get(kind).cloned() {
                let state = Arc::clone(&self.state);
                let d_model = Arc::clone(&driver);
                let kind = *kind;
                tokio::spawn(async move {
                    let _ = probe_model_singleflight(Arc::clone(&state), kind, d_model).await;
                    let _ = probe_quota_singleflight(state, kind, driver).await;
                });
            }
        }
    }

    /// 并发探测指定或全部已注册厂商的官方登录态、套餐与实时额度（支持并发合并、瞬态保旧与冷启秒出）。
    pub async fn probe_quotas(
        &self,
        filter: Option<ProviderKind>,
    ) -> Vec<(ProviderKind, ProviderQuotaSnapshot)> {
        let targets: Vec<ProviderKind> = match filter {
            Some(kind) => vec![kind],
            None => self.order.clone(),
        };
        let mut tasks = tokio::task::JoinSet::new();
        for (idx, kind) in targets.into_iter().enumerate() {
            let Some(driver) = self.drivers.get(&kind).cloned() else {
                continue;
            };
            let warm = {
                let mut guard = self.state.quota_cache.lock().await;
                guard.get_mut(&kind).and_then(|entry| {
                    if entry.disk_warm {
                        entry.disk_warm = false;
                        Some(entry.snapshot.clone())
                    } else {
                        None
                    }
                })
            };
            if let Some(cached) = warm {
                let _ = ensure_quota_flight(Arc::clone(&self.state), kind, driver).await;
                tasks.spawn(async move { (idx, kind, cached) });
                continue;
            }
            let state = Arc::clone(&self.state);
            tasks.spawn(async move {
                let snap = probe_quota_singleflight(state, kind, driver).await;
                (idx, kind, snap)
            });
        }
        let mut collected = Vec::new();
        while let Some(res) = tasks.join_next().await {
            if let Ok(item) = res {
                collected.push(item);
            }
        }
        collected.sort_by_key(|(idx, _, _)| *idx);
        collected
            .into_iter()
            .map(|(_, kind, snap)| (kind, snap))
            .collect()
    }

    /// 探测单个已注册厂商的可用性与模型列表（复用 TTL 缓存、冷启秒出并合并并发）。
    pub async fn probe_one(&self, kind: ProviderKind) -> Option<ProviderInfo> {
        let driver = self.drivers.get(&kind).cloned()?;
        let warm = {
            let mut guard = self.state.cache.lock().await;
            if let Some(entry) = guard.get_mut(&kind) {
                if entry.disk_warm {
                    entry.disk_warm = false;
                    Some(entry.info.clone())
                } else if entry.at.elapsed() < PROBE_CACHE_TTL {
                    return Some(entry.info.clone());
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(info) = warm {
            let _ = ensure_model_flight(Arc::clone(&self.state), kind, driver).await;
            return Some(info);
        }
        Some(probe_model_singleflight(Arc::clone(&self.state), kind, driver).await)
    }

    /// 并发探测全部已注册厂商的可用性与模型列表（命中有效缓存或冷启磁盘缓存时立即返回）。
    pub async fn probe_all(&self) -> Vec<ProviderInfo> {
        self.probe_with_policy(false).await.0
    }

    /// 跳过缓存强制并发重探全部厂商，返回最新列表以及是否相对上次快照发生变化。
    pub async fn refresh_all(&self) -> (Vec<ProviderInfo>, bool) {
        self.probe_with_policy(true).await
    }

    async fn probe_with_policy(&self, force_refresh: bool) -> (Vec<ProviderInfo>, bool) {
        let cached_hits: HashMap<ProviderKind, (ProviderInfo, bool)> = if force_refresh {
            HashMap::new()
        } else {
            let mut guard = self.state.cache.lock().await;
            guard
                .iter_mut()
                .filter(|(_, entry)| entry.disk_warm || entry.at.elapsed() < PROBE_CACHE_TTL)
                .map(|(k, entry)| {
                    let was_warm = entry.disk_warm;
                    entry.disk_warm = false;
                    (*k, (entry.info.clone(), was_warm))
                })
                .collect()
        };

        let mut tasks = tokio::task::JoinSet::new();
        let mut collected: Vec<(usize, ProviderInfo)> = Vec::with_capacity(self.order.len());
        for (idx, kind) in self.order.iter().enumerate() {
            if let Some((info, disk_warm)) = cached_hits.get(kind) {
                collected.push((idx, info.clone()));
                if *disk_warm && let Some(driver) = self.drivers.get(kind).cloned() {
                    let _ = ensure_model_flight(Arc::clone(&self.state), *kind, driver).await;
                }
                continue;
            }
            if let Some(driver) = self.drivers.get(kind).cloned() {
                let state = Arc::clone(&self.state);
                let kind = *kind;
                tasks.spawn(
                    async move { (idx, probe_model_singleflight(state, kind, driver).await) },
                );
            }
        }
        while let Some(res) = tasks.join_next().await {
            if let Ok(item) = res {
                collected.push(item);
            }
        }
        collected.sort_by_key(|(idx, _)| *idx);

        let providers: Vec<ProviderInfo> = collected.into_iter().map(|(_, info)| info).collect();
        let changed = {
            let mut last = self.state.last_snapshot.lock().await;
            let is_changed = last.as_ref().is_some_and(|prev| prev != &providers);
            *last = Some(providers.clone());
            is_changed
        };
        (providers, changed)
    }
}

async fn wait_flight<T: Clone>(mut rx: watch::Receiver<Option<T>>) -> Option<T> {
    if let Some(value) = rx.borrow().clone() {
        return Some(value);
    }
    while rx.changed().await.is_ok() {
        if let Some(value) = rx.borrow().clone() {
            return Some(value);
        }
    }
    rx.borrow().clone()
}

async fn ensure_model_flight(
    state: Arc<RegistryState>,
    kind: ProviderKind,
    driver: Arc<dyn SessionDriver>,
) -> watch::Receiver<Option<ProviderInfo>> {
    let mut inflight = state.inflight_models.lock().await;
    if let Some(existing) = inflight.get(&kind) {
        return existing.clone();
    }
    let (tx, rx) = watch::channel(None);
    inflight.insert(kind, rx.clone());
    let task_state = Arc::clone(&state);
    tokio::spawn(async move {
        let probed = tokio::time::timeout(MODEL_PROBE_TIMEOUT, driver.probe()).await;
        let (result, should_persist) = apply_model_probe(&task_state, kind, probed).await;
        if should_persist {
            task_state.persist_cache().await;
        }
        task_state.inflight_models.lock().await.remove(&kind);
        let _ = tx.send(Some(result));
    });
    rx
}

async fn probe_model_singleflight(
    state: Arc<RegistryState>,
    kind: ProviderKind,
    driver: Arc<dyn SessionDriver>,
) -> ProviderInfo {
    let rx = ensure_model_flight(state, kind, driver).await;
    wait_flight(rx)
        .await
        .unwrap_or_else(|| crate::session_kit::unavailable_provider_info(kind, kind.as_str(), ""))
}

async fn apply_model_probe(
    state: &RegistryState,
    kind: ProviderKind,
    probed: Result<ProviderInfo, tokio::time::error::Elapsed>,
) -> (ProviderInfo, bool) {
    let now_ms = now_epoch_ms();
    let mut guard = state.cache.lock().await;
    match probed {
        Ok(mut info) if info.available && !info.models.is_empty() => {
            info.stale = None;
            info.checked_at = Some(now_ms);
            guard.insert(
                kind,
                CachedProbe {
                    at: Instant::now(),
                    checked_at: now_ms,
                    disk_warm: false,
                    info: info.clone(),
                },
            );
            (info, true)
        }
        // CLI 明确返回不可用（如已卸载或测试主动下线）：清除旧缓存并同步落盘。
        Ok(mut info) if !info.available => {
            let had_cache = guard.remove(&kind).is_some();
            info.stale = None;
            info.checked_at = Some(now_ms);
            (info, had_cache)
        }
        // 超时或 CLI 可用但模型列表瞬态为空：有旧缓存则保旧标 `stale`，绝不抹除有效清单。
        transient => {
            if let Some(prev) = guard.get_mut(&kind) {
                prev.disk_warm = false;
                prev.info.stale = Some(true);
                prev.info.checked_at = Some(prev.checked_at);
                return (prev.info.clone(), false);
            }
            let info = match transient {
                Ok(mut info) => {
                    info.stale = None;
                    info.checked_at = Some(now_ms);
                    info
                }
                Err(_) => {
                    let mut info =
                        crate::session_kit::unavailable_provider_info(kind, kind.as_str(), "");
                    info.stale = Some(true);
                    info
                }
            };
            (info, false)
        }
    }
}

async fn ensure_quota_flight(
    state: Arc<RegistryState>,
    kind: ProviderKind,
    driver: Arc<dyn SessionDriver>,
) -> watch::Receiver<Option<ProviderQuotaSnapshot>> {
    let mut inflight = state.inflight_quotas.lock().await;
    if let Some(existing) = inflight.get(&kind) {
        return existing.clone();
    }
    let (tx, rx) = watch::channel(None);
    inflight.insert(kind, rx.clone());
    let task_state = Arc::clone(&state);
    tokio::spawn(async move {
        let probed = tokio::time::timeout(QUOTA_PROBE_TIMEOUT, driver.probe_quota()).await;
        let (result, should_persist) = apply_quota_probe(&task_state, kind, probed).await;
        if should_persist {
            task_state.persist_cache().await;
        }
        task_state.inflight_quotas.lock().await.remove(&kind);
        let _ = tx.send(Some(result));
    });
    rx
}

async fn probe_quota_singleflight(
    state: Arc<RegistryState>,
    kind: ProviderKind,
    driver: Arc<dyn SessionDriver>,
) -> ProviderQuotaSnapshot {
    let rx = ensure_quota_flight(state, kind, driver).await;
    wait_flight(rx).await.unwrap_or(ProviderQuotaSnapshot {
        stale: Some(true),
        ..ProviderQuotaSnapshot::default()
    })
}

async fn apply_quota_probe(
    state: &RegistryState,
    kind: ProviderKind,
    probed: Result<ProviderQuotaSnapshot, tokio::time::error::Elapsed>,
) -> (ProviderQuotaSnapshot, bool) {
    let now_ms = now_epoch_ms();
    let mut guard = state.quota_cache.lock().await;
    match probed {
        Ok(mut snap) if snap.confirmed_logged_out => {
            let had_cache = guard.remove(&kind).is_some();
            snap.logged_in = false;
            snap.buckets.clear();
            snap.stale = None;
            snap.checked_at = Some(now_ms);
            snap.transient_failure = false;
            snap.confirmed_logged_out = false;
            (snap, had_cache)
        }
        Ok(snap) if snap.transient_failure => preserve_quota_on_failure(&mut guard, kind),
        Err(_) => preserve_quota_on_failure(&mut guard, kind),
        Ok(mut snap) if snap.logged_in => {
            let checked_at = snap.checked_at.unwrap_or(now_ms);
            snap.checked_at = Some(checked_at);
            snap.stale = None;
            snap.transient_failure = false;
            snap.confirmed_logged_out = false;
            guard.insert(
                kind,
                CachedQuota {
                    checked_at,
                    disk_warm: false,
                    snapshot: snap.clone(),
                },
            );
            (snap, true)
        }
        Ok(mut snap) => {
            let had_cache = guard.remove(&kind).is_some();
            snap.stale = None;
            snap.checked_at = Some(now_ms);
            snap.transient_failure = false;
            snap.confirmed_logged_out = false;
            (snap, had_cache)
        }
    }
}

fn preserve_quota_on_failure(
    guard: &mut HashMap<ProviderKind, CachedQuota>,
    kind: ProviderKind,
) -> (ProviderQuotaSnapshot, bool) {
    if let Some(prev) = guard.get_mut(&kind) {
        prev.disk_warm = false;
        prev.snapshot.stale = Some(true);
        prev.snapshot.checked_at = Some(prev.checked_at);
        return (prev.snapshot.clone(), false);
    }
    (
        ProviderQuotaSnapshot {
            logged_in: false,
            plan_label: None,
            buckets: Vec::new(),
            checked_at: None,
            stale: Some(true),
            transient_failure: false,
            confirmed_logged_out: false,
        },
        false,
    )
}

#[cfg(test)]
#[path = "registry_tests.rs"]
mod tests;
