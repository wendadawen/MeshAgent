//! 厂商驱动注册表：统一管理 in-flight 并发合并、瞬态失败保旧标 `stale` 与磁盘冷启热加载缓存。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use mesh_protocol::{ProviderInfo, ProviderKind};
use tokio::sync::{Mutex, watch};

use crate::registry_cache::{
    CachedProbe, CachedQuota, build_disk_cache, cache_file_path, load_warm_caches,
    write_disk_cache_atomic,
};
use crate::registry_probe::{
    InflightGuard, InflightMap, apply_model_probe, apply_quota_probe, strip_checked_at, wait_flight,
};
use crate::traits::{ProviderQuotaSnapshot, SessionDriver};

/// 单厂商成功探测（可用且模型非空）的新鲜缓存时长，避免短时间内重复拉起外部 CLI。
const PROBE_CACHE_TTL: Duration = Duration::from_secs(300);
const MODEL_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const QUOTA_PROBE_TIMEOUT: Duration = Duration::from_secs(12);

struct Singleflight<T> {
    inflight: InflightMap<T>,
    /// 每厂商最近一次发起的探测 `flight_id`，用于丢弃覆盖后迟到的旧航班结果。
    latest: std::sync::Mutex<HashMap<ProviderKind, u64>>,
}

impl<T: Clone + Send + Sync + 'static> Singleflight<T> {
    fn new() -> Self {
        Self {
            inflight: Arc::new(std::sync::Mutex::new(HashMap::new())),
            latest: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn is_stale(&self, kind: ProviderKind, flight_id: u64) -> bool {
        self.latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&kind)
            .copied()
            .is_some_and(|latest| latest != flight_id)
    }

    fn ensure<Fut, F>(
        &self,
        state: Arc<RegistryState>,
        kind: ProviderKind,
        force_new: bool,
        run: F,
    ) -> watch::Receiver<Option<T>>
    where
        F: FnOnce(Arc<RegistryState>, u64) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = (T, bool)> + Send + 'static,
    {
        if state.is_shutdown() {
            let (_tx, rx) = watch::channel(None);
            return rx;
        }
        let mut inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        if !force_new && let Some((_, existing)) = inflight.get(&kind) {
            return existing.clone();
        }
        let flight_id = state.next_flight_id.fetch_add(1, Ordering::SeqCst);
        self.latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(kind, flight_id);
        let (tx, rx) = watch::channel(None);
        inflight.insert(kind, (flight_id, rx.clone()));
        drop(inflight);
        let guard = InflightGuard {
            map: Arc::clone(&self.inflight),
            kind,
            id: flight_id,
        };
        let state_track = Arc::clone(&state);
        state_track.spawn_tracked(async move {
            let _guard = guard;
            let (result, should_persist) = run(Arc::clone(&state), flight_id).await;
            _guard.clear();
            let _ = tx.send(Some(result));
            if should_persist && !state.is_shutdown() {
                state.schedule_persist();
            }
        });
        rx
    }
}

#[derive(Default)]
struct SnapshotState {
    seq: u64,
    providers: Option<Vec<ProviderInfo>>,
}

struct RegistryState {
    cache_path: Option<PathBuf>,
    write_lock: Mutex<()>,
    io_gate: Arc<std::sync::Mutex<()>>,
    persist_seq: AtomicU64,
    persisted_seq: watch::Sender<u64>,
    next_flight_id: AtomicU64,
    next_snapshot_seq: AtomicU64,
    cache: Mutex<HashMap<ProviderKind, CachedProbe>>,
    quota_cache: Mutex<HashMap<ProviderKind, CachedQuota>>,
    model_flight: Singleflight<ProviderInfo>,
    quota_flight: Singleflight<ProviderQuotaSnapshot>,
    last_snapshot: Mutex<SnapshotState>,
    shutdown: watch::Sender<bool>,
    bg_tasks: std::sync::Mutex<Vec<tokio::task::AbortHandle>>,
}

impl RegistryState {
    fn new(cache_dir: Option<PathBuf>) -> Self {
        let cache_path = cache_dir.map(|dir| cache_file_path(&dir));
        let (models, quotas) = cache_path
            .as_deref()
            .map(load_warm_caches)
            .unwrap_or_default();
        let (persisted_seq, _) = watch::channel(0);
        let (shutdown, _) = watch::channel(false);
        Self {
            cache_path,
            write_lock: Mutex::new(()),
            io_gate: Arc::new(std::sync::Mutex::new(())),
            persist_seq: AtomicU64::new(0),
            persisted_seq,
            next_flight_id: AtomicU64::new(1),
            next_snapshot_seq: AtomicU64::new(1),
            cache: Mutex::new(models),
            quota_cache: Mutex::new(quotas),
            model_flight: Singleflight::new(),
            quota_flight: Singleflight::new(),
            last_snapshot: Mutex::new(SnapshotState::default()),
            shutdown,
            bg_tasks: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn is_shutdown(&self) -> bool {
        *self.shutdown.borrow()
    }

    /// 派生受 `Drop` 停机信号与 `AbortHandle` 双重保护的后台任务。
    fn spawn_tracked<Fut>(&self, fut: Fut)
    where
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        if self.is_shutdown() {
            return;
        }
        let mut shutdown_rx = self.shutdown.subscribe();
        let handle = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = shutdown_rx.wait_for(|&stopped| stopped) => {}
                () = fut => {}
            }
        });
        let mut tasks = self.bg_tasks.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_shutdown() {
            handle.abort();
            return;
        }
        tasks.retain(|h| !h.is_finished());
        tasks.push(handle.abort_handle());
    }

    fn shutdown_all(&self) {
        self.shutdown.send_replace(true);
        // 与 spawn_blocking 写盘临界区互斥等待退出，保证 Drop 返回后绝不再创建或改写缓存文件。
        let _io = self.io_gate.lock().unwrap_or_else(|e| e.into_inner());
        let handles = std::mem::take(&mut *self.bg_tasks.lock().unwrap_or_else(|e| e.into_inner()));
        for handle in handles {
            handle.abort();
        }
    }

    fn schedule_persist(self: &Arc<Self>) {
        if self.cache_path.is_none() || self.is_shutdown() {
            return;
        }
        let target_seq = self.persist_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let state = Arc::clone(self);
        self.spawn_tracked(async move {
            state.persist_cache(target_seq).await;
        });
    }

    async fn persist_cache(&self, target_seq: u64) {
        let Some(path) = self.cache_path.clone() else {
            return;
        };
        let _guard = self.write_lock.lock().await;
        if self.is_shutdown() || *self.persisted_seq.borrow() >= target_seq {
            return;
        }
        let current_seq = self.persist_seq.load(Ordering::SeqCst);
        let disk = {
            let models = self.cache.lock().await;
            let quotas = self.quota_cache.lock().await;
            build_disk_cache(&models, &quotas)
        };
        let path_for_log = path.clone();
        let shutdown_check = self.shutdown.subscribe();
        let io_gate = Arc::clone(&self.io_gate);
        match tokio::task::spawn_blocking(move || {
            let _io = io_gate.lock().unwrap_or_else(|e| e.into_inner());
            if *shutdown_check.borrow() {
                return Ok(false);
            }
            write_disk_cache_atomic(&path, &disk).map(|()| true)
        })
        .await
        {
            Ok(Ok(true)) => {
                self.persisted_seq.send_replace(current_seq);
            }
            Ok(Ok(false)) => {}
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

impl Drop for ProviderRegistry {
    fn drop(&mut self) {
        self.state.shutdown_all();
    }
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderRegistry {
    fn from_cache_dir(cache_dir: Option<PathBuf>) -> Self {
        Self {
            drivers: HashMap::new(),
            order: Vec::new(),
            state: Arc::new(RegistryState::new(cache_dir)),
        }
    }

    /// 纯内存模式创建注册表（默认单测与无需落盘场景使用）。
    pub fn new() -> Self {
        Self::from_cache_dir(None)
    }

    /// 启用磁盘冷启热加载缓存（存储于 `data_dir/runtime/provider-cache.json`）。
    pub fn with_cache_dir(data_dir: PathBuf) -> Self {
        Self::from_cache_dir(Some(data_dir))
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

    /// 后台静默刷新全部已注册厂商模型与额度（不阻塞启动路径，随注册表 `Drop` 立即中止）。
    pub fn spawn_background_refresh(&self) {
        for kind in &self.order {
            if let Some(driver) = self.drivers.get(kind).cloned() {
                let state = Arc::clone(&self.state);
                let d_model = Arc::clone(&driver);
                let kind = *kind;
                self.state.spawn_tracked(async move {
                    let _ =
                        probe_model_singleflight(Arc::clone(&state), kind, d_model, false).await;
                    if !state.is_shutdown() {
                        let _ = probe_quota_singleflight(state, kind, driver, false).await;
                    }
                });
            }
        }
    }

    /// 冲刷尚未落盘的最新缓存快照（供优雅停机前调用，失败批次会自动重试一次而不会无限自旋）。
    pub async fn flush_persist(&self) {
        let target = self.state.persist_seq.load(Ordering::SeqCst);
        if target == 0 || *self.state.persisted_seq.borrow() >= target {
            return;
        }
        self.state.persist_cache(target).await;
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
                    if entry.disk_warm && entry.generation == driver.quota_generation() {
                        entry.disk_warm = false;
                        entry.prune(kind, crate::quota::now_epoch_ms());
                        Some(entry.snapshot.clone())
                    } else {
                        None
                    }
                })
            };
            if let Some(cached) = warm {
                let _ = ensure_quota_flight(Arc::clone(&self.state), kind, driver, false, false);
                tasks.spawn(async move { (idx, kind, cached) });
                continue;
            }
            let rx = ensure_quota_flight(Arc::clone(&self.state), kind, driver, false, true);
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

    /// 探测单个已注册厂商的可用性与模型列表（命中内存/磁盘缓存零等待直出，过期仅后台静默刷新）。
    pub async fn probe_one(&self, kind: ProviderKind) -> Option<ProviderInfo> {
        let driver = self.drivers.get(&kind).cloned()?;
        let stale_cached = {
            let mut guard = self.state.cache.lock().await;
            if let Some(entry) = guard.get_mut(&kind) {
                if !entry.disk_warm && entry.at.is_some_and(|at| at.elapsed() < PROBE_CACHE_TTL) {
                    return Some(entry.info.clone());
                }
                entry.disk_warm = false;
                let mut info = entry.info.clone();
                info.stale = Some(true);
                Some(info)
            } else {
                None
            }
        };
        if let Some(info) = stale_cached {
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
                .filter(|(_, entry)| {
                    entry.disk_warm || entry.at.is_some_and(|at| at.elapsed() < PROBE_CACHE_TTL)
                })
                .map(|(k, entry)| {
                    let was_warm = entry.disk_warm;
                    entry.disk_warm = false;
                    (*k, (entry.info.clone(), was_warm))
                })
                .collect()
        };

        if force_refresh {
            let mut inv = tokio::task::JoinSet::new();
            for kind in &self.order {
                if let Some(driver) = self.drivers.get(kind).cloned() {
                    inv.spawn(async move {
                        let _ = tokio::time::timeout(
                            MODEL_PROBE_TIMEOUT,
                            driver.invalidate_probe_caches(),
                        )
                        .await;
                    });
                }
            }
            while inv.join_next().await.is_some() {}
        }
        // 须在所有 invalidate_probe_caches().await 之后再分配快照序号，避免并发刷新序号与航班号倒挂。
        let snapshot_seq =
            force_refresh.then(|| self.state.next_snapshot_seq.fetch_add(1, Ordering::SeqCst));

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
        let semantic = strip_checked_at(&providers);
        let changed = {
            let mut last = self.state.last_snapshot.lock().await;
            match snapshot_seq {
                Some(seq) => {
                    if seq < last.seq {
                        false
                    } else {
                        let is_changed = last
                            .providers
                            .as_ref()
                            .is_some_and(|prev| prev != &semantic);
                        last.seq = seq;
                        last.providers = Some(semantic);
                        is_changed
                    }
                }
                None => {
                    if last.providers.is_none() {
                        last.seq = 0;
                        last.providers = Some(semantic);
                    }
                    false
                }
            }
        };
        (providers, changed)
    }
}

fn ensure_model_flight(
    state: Arc<RegistryState>,
    kind: ProviderKind,
    driver: Arc<dyn SessionDriver>,
    force_new: bool,
) -> watch::Receiver<Option<ProviderInfo>> {
    state.model_flight.ensure(
        Arc::clone(&state),
        kind,
        force_new,
        move |task_state, id| async move {
            let probed = tokio::time::timeout(MODEL_PROBE_TIMEOUT, driver.probe()).await;
            let mut cache = task_state.cache.lock().await;
            let is_stale = task_state.model_flight.is_stale(kind, id);
            apply_model_probe(&mut cache, kind, driver.as_ref(), probed, is_stale)
        },
    )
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

fn ensure_quota_flight(
    state: Arc<RegistryState>,
    kind: ProviderKind,
    driver: Arc<dyn SessionDriver>,
    force_new: bool,
    invalidate_caches: bool,
) -> watch::Receiver<Option<ProviderQuotaSnapshot>> {
    state.quota_flight.ensure(
        Arc::clone(&state),
        kind,
        force_new,
        move |task_state, id| async move {
            let probed = tokio::time::timeout(QUOTA_PROBE_TIMEOUT, async {
                if invalidate_caches {
                    driver.invalidate_quota_caches().await;
                }
                driver.probe_quota().await
            })
            .await;
            let generation = driver.quota_generation();
            let mut cache = task_state.quota_cache.lock().await;
            if generation != driver.quota_generation() {
                return (
                    ProviderQuotaSnapshot {
                        stale: Some(true),
                        ..Default::default()
                    },
                    false,
                );
            }
            let is_stale = task_state.quota_flight.is_stale(kind, id);
            let invalidated = cache
                .get(&kind)
                .is_some_and(|entry| entry.generation != generation);
            if invalidated {
                cache.remove(&kind);
            }
            let (snapshot, persist) = apply_quota_probe(&mut cache, kind, probed, is_stale);
            if let Some(entry) = cache.get_mut(&kind) {
                entry.generation = generation;
            }
            (snapshot, persist || invalidated)
        },
    )
}

async fn probe_quota_singleflight(
    state: Arc<RegistryState>,
    kind: ProviderKind,
    driver: Arc<dyn SessionDriver>,
    force_new: bool,
) -> ProviderQuotaSnapshot {
    let rx = ensure_quota_flight(state, kind, driver, force_new, false);
    wait_flight(rx).await.unwrap_or(ProviderQuotaSnapshot {
        stale: Some(true),
        ..ProviderQuotaSnapshot::default()
    })
}

#[cfg(test)]
#[path = "registry_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "registry_extra_tests.rs"]
mod extra_tests;
