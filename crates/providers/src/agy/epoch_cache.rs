//! 泛型代号隔离的异步 TTL 缓存（供 `agy` 探测与额度缓存共用）。
//!
//! 通过 `clear_epoch` 隔离跨 `clear()` 的旧任务回写，通过按键维护的发起/已提交代号
//! 防止并发旧结果覆盖新缓存；`CacheAction::Ignore { advance_epoch: false }` 允许瞬态失败
//! 不推进已提交代号，避免吞掉并发明确失效（如登出）。

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

/// 单次异步回源结束后的缓存更新策略。
pub(super) enum CacheAction<V> {
    /// 写入有效缓存并清除该键失败冷却，推进已提交代号。
    Store(V),
    /// 若配置了冷却期且当前无有效缓存，则写入失败冷却并推进已提交代号。
    Cooldown,
    /// 明确失效（如确认登出）：清除缓存与冷却，推进已提交代号。
    Evict,
    /// 不修改缓存内容；仅在 `advance_epoch` 为真时推进已提交代号。
    Ignore { advance_epoch: bool },
}

struct CacheInner<K, V> {
    clear_epoch: u64,
    next_epoch: u64,
    applied_epochs: HashMap<K, (Instant, u64)>,
    entries: HashMap<K, (Instant, V)>,
    cooldowns: HashMap<K, Instant>,
}

impl<K, V> Default for CacheInner<K, V> {
    fn default() -> Self {
        Self {
            clear_epoch: 0,
            next_epoch: 0,
            applied_epochs: HashMap::new(),
            entries: HashMap::new(),
            cooldowns: HashMap::new(),
        }
    }
}

/// 实例级代号隔离异步 TTL 缓存（零全局静态态）。
pub(super) struct EpochTtlCache<K, V> {
    ttl: Duration,
    cooldown: Option<Duration>,
    inner: Mutex<CacheInner<K, V>>,
}

impl<K, V> EpochTtlCache<K, V>
where
    K: Eq + Hash + Clone,
    V: Clone + Default,
{
    pub(super) fn new(ttl: Duration, cooldown: Option<Duration>) -> Self {
        Self {
            ttl,
            cooldown,
            inner: Mutex::new(CacheInner::default()),
        }
    }

    /// 清空全部缓存、冷却与代号记录（供强制刷新穿透）。
    pub(super) async fn clear(&self) {
        let mut guard = self.inner.lock().await;
        guard.clear_epoch = guard.clear_epoch.wrapping_add(1);
        guard.applied_epochs.clear();
        guard.entries.clear();
        guard.cooldowns.clear();
    }

    /// 命中未过期缓存直接返回；处于冷却期返回 `V::default()`；否则锁外执行回源，
    /// 完成后以完成时刻回写并清理过期条目。
    pub(super) async fn get_or_fetch_with_clock<C, F, Fut, A>(
        &self,
        key: &K,
        now_fn: C,
        fetch_fn: F,
        classify: A,
    ) -> V
    where
        C: Fn() -> Instant,
        F: FnOnce() -> Fut,
        Fut: Future<Output = V>,
        A: FnOnce(&V) -> CacheAction<V>,
    {
        let before = now_fn();
        let (clear_epoch, my_epoch) = {
            let mut guard = self.inner.lock().await;
            self.prune_expired(&mut guard, before);
            if let Some((_, cached)) = guard.entries.get(key) {
                return cached.clone();
            }
            if guard.cooldowns.contains_key(key) {
                return V::default();
            }
            let clear_epoch = guard.clear_epoch;
            guard.next_epoch = guard.next_epoch.wrapping_add(1);
            (clear_epoch, guard.next_epoch)
        };
        let result = fetch_fn().await;
        let finished_at = now_fn();
        let mut guard = self.inner.lock().await;
        if guard.clear_epoch != clear_epoch
            || guard
                .applied_epochs
                .get(key)
                .is_some_and(|&(_, applied)| my_epoch < applied)
        {
            return result;
        }
        self.prune_expired(&mut guard, finished_at);
        match classify(&result) {
            CacheAction::Store(value) => {
                guard.cooldowns.remove(key);
                guard.entries.insert(key.clone(), (finished_at, value));
                guard
                    .applied_epochs
                    .insert(key.clone(), (finished_at, my_epoch));
            }
            CacheAction::Cooldown => {
                if self.cooldown.is_some() && !guard.entries.contains_key(key) {
                    guard.cooldowns.insert(key.clone(), finished_at);
                }
                guard
                    .applied_epochs
                    .insert(key.clone(), (finished_at, my_epoch));
            }
            CacheAction::Evict => {
                guard.entries.remove(key);
                guard.cooldowns.remove(key);
                guard
                    .applied_epochs
                    .insert(key.clone(), (finished_at, my_epoch));
            }
            CacheAction::Ignore { advance_epoch } => {
                if advance_epoch {
                    guard
                        .applied_epochs
                        .insert(key.clone(), (finished_at, my_epoch));
                }
            }
        }
        result
    }

    fn prune_expired(&self, inner: &mut CacheInner<K, V>, now: Instant) {
        let ttl = self.ttl;
        inner
            .entries
            .retain(|_, (cached_at, _)| now.saturating_duration_since(*cached_at) < ttl);
        if let Some(cooldown) = self.cooldown {
            inner
                .cooldowns
                .retain(|_, failed_at| now.saturating_duration_since(*failed_at) < cooldown);
        }
        // 同步清理已超过有效期且不再有活跃缓存/冷却的过时代号键，防止键表无限增长。
        let epoch_ttl = ttl.max(self.cooldown.unwrap_or(Duration::ZERO));
        let entries = &inner.entries;
        let cooldowns = &inner.cooldowns;
        inner.applied_epochs.retain(|key, (applied_at, _)| {
            entries.contains_key(key)
                || cooldowns.contains_key(key)
                || now.saturating_duration_since(*applied_at) < epoch_ttl
        });
    }

    #[cfg(test)]
    pub(super) async fn get_or_fetch_with<F, Fut, A>(
        &self,
        key: &K,
        now: Instant,
        fetch_fn: F,
        classify: A,
    ) -> V
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = V>,
        A: FnOnce(&V) -> CacheAction<V>,
    {
        self.get_or_fetch_with_clock(key, || now, fetch_fn, classify)
            .await
    }

    #[cfg(test)]
    pub(super) async fn entry(&self, key: &K) -> Option<V> {
        self.inner
            .lock()
            .await
            .entries
            .get(key)
            .map(|(_, v)| v.clone())
    }

    #[cfg(test)]
    pub(super) async fn has_cooldown(&self, key: &K) -> bool {
        self.inner.lock().await.cooldowns.contains_key(key)
    }

    #[cfg(test)]
    pub(super) async fn cooldowns_empty(&self) -> bool {
        self.inner.lock().await.cooldowns.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::Notify;

    use super::*;

    fn classify_opt(v: &Option<String>) -> CacheAction<Option<String>> {
        match v {
            Some(s) => CacheAction::Store(Some(s.clone())),
            None => CacheAction::Cooldown,
        }
    }

    async fn spawn_paused(
        cache: &Arc<EpochTtlCache<String, Option<String>>>,
        key: &str,
        result: Option<&str>,
    ) -> (Arc<Notify>, tokio::task::JoinHandle<Option<String>>) {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let result = result.map(str::to_owned);
        let task = tokio::spawn({
            let cache = Arc::clone(cache);
            let key = key.to_owned();
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            async move {
                cache
                    .get_or_fetch_with_clock(
                        &key,
                        Instant::now,
                        move || async move {
                            started.notify_one();
                            release.notified().await;
                            result
                        },
                        classify_opt,
                    )
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("fetch 启动");
        (release, task)
    }

    #[tokio::test]
    async fn clear_during_inflight_discards_stale_entry_and_cooldown() {
        let cache = Arc::new(EpochTtlCache::new(
            Duration::from_secs(60),
            Some(Duration::from_secs(60)),
        ));
        let (rel_store, task_store) = spawn_paused(&cache, "k-store", Some("stale")).await;
        let (rel_fail, task_fail) = spawn_paused(&cache, "k-fail", None).await;
        cache.clear().await;
        rel_store.notify_one();
        rel_fail.notify_one();
        tokio::time::timeout(Duration::from_secs(2), task_store)
            .await
            .expect("store 完成")
            .expect("无 panic");
        tokio::time::timeout(Duration::from_secs(2), task_fail)
            .await
            .expect("fail 完成")
            .expect("无 panic");
        assert!(cache.entry(&"k-store".into()).await.is_none());
        assert!(!cache.has_cooldown(&"k-fail".into()).await);
    }

    #[tokio::test]
    async fn concurrent_same_key_older_result_cannot_overwrite_newer_entry() {
        let cache = Arc::new(EpochTtlCache::new(
            Duration::from_secs(60),
            Some(Duration::from_secs(60)),
        ));
        let key = "k-dual".to_owned();
        let (rel_a, task_a) = spawn_paused(&cache, &key, None).await;
        let res_b = cache
            .get_or_fetch_with_clock(
                &key,
                Instant::now,
                || async { Some("fresh".into()) },
                classify_opt,
            )
            .await;
        assert_eq!(res_b.as_deref(), Some("fresh"));
        rel_a.notify_one();
        tokio::time::timeout(Duration::from_secs(2), task_a)
            .await
            .expect("A 完成")
            .expect("无 panic");
        assert_eq!(cache.entry(&key).await.flatten().as_deref(), Some("fresh"));
        assert!(!cache.has_cooldown(&key).await);
    }

    #[tokio::test]
    async fn concurrent_distinct_keys_do_not_cancel_each_other() {
        let cache = Arc::new(EpochTtlCache::new(
            Duration::from_secs(60),
            Some(Duration::from_secs(60)),
        ));
        let (rel_a, task_a) = spawn_paused(&cache, "k-a", Some("v1")).await;
        let res_b = cache
            .get_or_fetch_with_clock(
                &"k-b".into(),
                Instant::now,
                || async { Some("v2".into()) },
                classify_opt,
            )
            .await;
        assert_eq!(res_b.as_deref(), Some("v2"));
        rel_a.notify_one();
        tokio::time::timeout(Duration::from_secs(2), task_a)
            .await
            .expect("A 完成")
            .expect("无 panic");
        assert_eq!(
            cache.entry(&"k-a".into()).await.flatten().as_deref(),
            Some("v1")
        );
        assert_eq!(
            cache.entry(&"k-b".into()).await.flatten().as_deref(),
            Some("v2")
        );
    }

    #[tokio::test]
    async fn prune_expired_cleans_stale_epoch_keys() {
        let cache = EpochTtlCache::new(Duration::from_secs(60), Some(Duration::from_secs(60)));
        let t0 = Instant::now();
        let _ = cache
            .get_or_fetch_with(
                &"old-key".to_owned(),
                t0,
                || async { Some("v1".into()) },
                classify_opt,
            )
            .await;
        assert_eq!(cache.inner.lock().await.applied_epochs.len(), 1);
        let _ = cache
            .get_or_fetch_with(
                &"new-key".to_owned(),
                t0 + Duration::from_secs(61),
                || async { Some("v2".into()) },
                classify_opt,
            )
            .await;
        let inner = cache.inner.lock().await;
        assert!(!inner.applied_epochs.contains_key("old-key"));
        assert!(inner.applied_epochs.contains_key("new-key"));
    }
}
