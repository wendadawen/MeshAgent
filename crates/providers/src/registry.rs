//! 厂商驱动注册表：统一管理 in-flight 并发合并、瞬态失败保旧标 `stale` 与磁盘冷启热加载缓存。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mesh_protocol::{ProviderInfo, ProviderKind};
use tokio::sync::{Mutex, watch};

use crate::quota::now_epoch_ms;
use crate::registry_cache::{
    CachedProbe, CachedQuota, build_disk_cache, cache_file_path, load_warm_caches,
    write_disk_cache_atomic,
};
use crate::traits::{ProviderQuotaSnapshot, SessionDriver};

/// 单厂商成功探测（可用且模型非空）的短缓存时长，避免多端连入频繁重复拉起 CLI。
const PROBE_CACHE_TTL: Duration = Duration::from_secs(60);
const MODEL_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const QUOTA_PROBE_TIMEOUT: Duration = Duration::from_secs(12);

type InflightMap<T> =
    Arc<std::sync::Mutex<HashMap<ProviderKind, (u64, watch::Receiver<Option<T>>)>>>;

/// RAII 守卫：确保探测任务退出、取消或 panic 时同步移除对应 `flight_id` 占位，防止永久锁死后续探测。
struct InflightGuard<T> {
    map: InflightMap<T>,
    kind: ProviderKind,
    id: u64,
}

impl<T> InflightGuard<T> {
    fn clear(&self) {
        let mut guard = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if guard.get(&self.kind).is_some_and(|(id, _)| *id == self.id) {
            guard.remove(&self.kind);
        }
    }
}

impl<T> Drop for InflightGuard<T> {
    fn drop(&mut self) {
        self.clear();
    }
}

struct RegistryState {
    cache_path: Option<PathBuf>,
    write_lock: Mutex<()>,
    persist_seq: AtomicU64,
    persisted_seq: watch::Sender<u64>,
    next_flight_id: AtomicU64,
    cache: Mutex<HashMap<ProviderKind, CachedProbe>>,
    quota_cache: Mutex<HashMap<ProviderKind, CachedQuota>>,
    inflight_models: InflightMap<ProviderInfo>,
    inflight_quotas: InflightMap<ProviderQuotaSnapshot>,
    last_snapshot: Mutex<Option<Vec<ProviderInfo>>>,
}

impl RegistryState {
    fn new(cache_dir: Option<PathBuf>) -> Self {
        let cache_path = cache_dir.map(|dir| cache_file_path(&dir));
        let (models, quotas) = cache_path
            .as_deref()
            .map(|path| load_warm_caches(path, PROBE_CACHE_TTL))
            .unwrap_or_default();
        let (persisted_seq, _) = watch::channel(0);
        Self {
            cache_path,
            write_lock: Mutex::new(()),
            persist_seq: AtomicU64::new(0),
            persisted_seq,
            next_flight_id: AtomicU64::new(1),
            cache: Mutex::new(models),
            quota_cache: Mutex::new(quotas),
            inflight_models: Arc::new(std::sync::Mutex::new(HashMap::new())),
            inflight_quotas: Arc::new(std::sync::Mutex::new(HashMap::new())),
            last_snapshot: Mutex::new(None),
        }
    }

    /// 异步调度串行化磁盘落盘，不阻塞并发探测等待者；同一时刻的多次变更自动合并为最新快照。
    fn schedule_persist(self: &Arc<Self>) {
        if self.cache_path.is_none() {
            return;
        }
        let target_seq = self.persist_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let state = Arc::clone(self);
        tokio::spawn(async move {
            state.persist_cache(target_seq).await;
        });
    }

    async fn persist_cache(&self, target_seq: u64) {
        let Some(path) = self.cache_path.clone() else {
            return;
        };
        let _guard = self.write_lock.lock().await;
        if *self.persisted_seq.borrow() >= target_seq {
            return;
        }
        let current_seq = self.persist_seq.load(Ordering::SeqCst);
        let disk = {
            let models = self.cache.lock().await;
            let quotas = self.quota_cache.lock().await;
            build_disk_cache(&models, &quotas)
        };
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
        self.persisted_seq.send_replace(current_seq);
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
                    let _ =
                        probe_model_singleflight(Arc::clone(&state), kind, d_model, false).await;
                    let _ = probe_quota_singleflight(state, kind, driver).await;
                });
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn flush_persist_for_test(&self) {
        let target = self.state.persist_seq.load(Ordering::SeqCst);
        let mut rx = self.state.persisted_seq.subscribe();
        let _ = rx.wait_for(|&done| done >= target).await;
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
                let _ = ensure_quota_flight(Arc::clone(&self.state), kind, driver);
                tasks.spawn(async move { (idx, kind, cached) });
                continue;
            }
            let rx = ensure_quota_flight(Arc::clone(&self.state), kind, driver);
            tasks.spawn(async move {
                let snap = wait_flight(rx).await.unwrap_or(ProviderQuotaSnapshot {
                    stale: Some(true),
                    ..ProviderQuotaSnapshot::default()
                });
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
            let _ = ensure_model_flight(Arc::clone(&self.state), kind, driver, false);
            return Some(info);
        }
        Some(probe_model_singleflight(Arc::clone(&self.state), kind, driver, false).await)
    }

    /// 并发探测全部已注册厂商的可用性与模型列表（命中有效缓存或冷启磁盘缓存时立即返回）。
    pub async fn probe_all(&self) -> Vec<ProviderInfo> {
        self.probe_with_policy(false).await.0
    }

    /// 跳过缓存与驱动私有冷却强制并发重探全部厂商，返回最新列表以及是否相对上次快照发生变化。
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
                    let _ = ensure_model_flight(Arc::clone(&self.state), *kind, driver, false);
                }
                continue;
            }
            if let Some(driver) = self.drivers.get(kind).cloned() {
                if force_refresh {
                    driver.invalidate_probe_caches().await;
                }
                let (label, protocol) = driver.display_meta();
                let rx = ensure_model_flight(Arc::clone(&self.state), *kind, driver, force_refresh);
                let kind = *kind;
                tasks.spawn(async move {
                    let info = wait_flight(rx).await.unwrap_or_else(|| {
                        crate::session_kit::unavailable_provider_info(kind, label, protocol)
                    });
                    (idx, info)
                });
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

fn ensure_model_flight(
    state: Arc<RegistryState>,
    kind: ProviderKind,
    driver: Arc<dyn SessionDriver>,
    force_new: bool,
) -> watch::Receiver<Option<ProviderInfo>> {
    let mut inflight = state
        .inflight_models
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !force_new && let Some((_, existing)) = inflight.get(&kind) {
        return existing.clone();
    }
    let flight_id = state.next_flight_id.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = watch::channel(None);
    inflight.insert(kind, (flight_id, rx.clone()));
    drop(inflight);
    let guard = InflightGuard {
        map: Arc::clone(&state.inflight_models),
        kind,
        id: flight_id,
    };
    let task_state = Arc::clone(&state);
    tokio::spawn(async move {
        let _guard = guard;
        let probed = tokio::time::timeout(MODEL_PROBE_TIMEOUT, driver.probe()).await;
        let (result, should_persist) =
            apply_model_probe(&task_state, kind, driver.as_ref(), probed).await;
        _guard.clear();
        let _ = tx.send(Some(result));
        if should_persist {
            task_state.schedule_persist();
        }
    });
    rx
}

async fn probe_model_singleflight(
    state: Arc<RegistryState>,
    kind: ProviderKind,
    driver: Arc<dyn SessionDriver>,
    force_new: bool,
) -> ProviderInfo {
    let (label, protocol) = driver.display_meta();
    let rx = ensure_model_flight(state, kind, driver, force_new);
    wait_flight(rx)
        .await
        .unwrap_or_else(|| crate::session_kit::unavailable_provider_info(kind, label, protocol))
}

async fn apply_model_probe(
    state: &RegistryState,
    kind: ProviderKind,
    driver: &dyn SessionDriver,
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
                    let (label, protocol) = driver.display_meta();
                    let mut info =
                        crate::session_kit::unavailable_provider_info(kind, label, protocol);
                    info.stale = Some(true);
                    info
                }
            };
            (info, false)
        }
    }
}

fn ensure_quota_flight(
    state: Arc<RegistryState>,
    kind: ProviderKind,
    driver: Arc<dyn SessionDriver>,
) -> watch::Receiver<Option<ProviderQuotaSnapshot>> {
    let mut inflight = state
        .inflight_quotas
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((_, existing)) = inflight.get(&kind) {
        return existing.clone();
    }
    let flight_id = state.next_flight_id.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = watch::channel(None);
    inflight.insert(kind, (flight_id, rx.clone()));
    drop(inflight);
    let guard = InflightGuard {
        map: Arc::clone(&state.inflight_quotas),
        kind,
        id: flight_id,
    };
    let task_state = Arc::clone(&state);
    tokio::spawn(async move {
        let _guard = guard;
        let probed = tokio::time::timeout(QUOTA_PROBE_TIMEOUT, driver.probe_quota()).await;
        let (result, should_persist) = apply_quota_probe(&task_state, kind, probed).await;
        _guard.clear();
        let _ = tx.send(Some(result));
        if should_persist {
            task_state.schedule_persist();
        }
    });
    rx
}

async fn probe_quota_singleflight(
    state: Arc<RegistryState>,
    kind: ProviderKind,
    driver: Arc<dyn SessionDriver>,
) -> ProviderQuotaSnapshot {
    let rx = ensure_quota_flight(state, kind, driver);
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
