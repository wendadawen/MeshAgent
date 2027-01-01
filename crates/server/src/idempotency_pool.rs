//! 按会话隔离的统一幂等去重池：带全局会话数上限、全局字节上限、过期空桶清理与取消安全 RAII 租约。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::idempotency::{IdempotencyCache, IdempotencyConfig, IdempotencyGuard, ReserveError};

/// 按会话隔离的全局幂等池配置。
#[derive(Debug, Clone, Copy)]
pub(crate) struct SessionPoolConfig {
    pub ttl: Duration,
    pub max_entries: usize,
    pub max_per_session_bytes: usize,
    pub max_inflight_per_session: usize,
    pub max_sessions: usize,
    pub max_global_bytes: usize,
}

struct SessionBucket<V: Clone> {
    generation: u64,
    cache: Arc<IdempotencyCache<String, V>>,
    last_used: Instant,
    inflight: usize,
    bytes: usize,
}

struct PoolInner<V: Clone> {
    next_gen: u64,
    buckets: HashMap<String, SessionBucket<V>>,
    total_bytes: usize,
}

impl<V: Clone> Default for PoolInner<V> {
    fn default() -> Self {
        Self {
            next_gen: 0,
            buckets: HashMap::new(),
            total_bytes: 0,
        }
    }
}

impl<V: Clone> PoolInner<V> {
    fn sync_bucket(bucket: &mut SessionBucket<V>, total_bytes: &mut usize) {
        let actual = bucket.cache.total_bytes();
        if actual >= bucket.bytes {
            *total_bytes = total_bytes.saturating_add(actual - bucket.bytes);
        } else {
            *total_bytes = total_bytes.saturating_sub(bucket.bytes - actual);
        }
        bucket.bytes = actual;
    }

    fn sync_all_bytes(&mut self) {
        let mut total = 0usize;
        for bucket in self.buckets.values_mut() {
            let actual = bucket.cache.total_bytes();
            bucket.bytes = actual;
            total = total.saturating_add(actual);
        }
        self.total_bytes = total;
    }

    fn purge_expired(&mut self, ttl: Duration, now: Instant) {
        let mut freed = 0usize;
        self.buckets.retain(|_, b| {
            let expired = b.inflight == 0 && now.duration_since(b.last_used) >= ttl;
            if expired {
                freed = freed.saturating_add(b.bytes);
            }
            !expired
        });
        self.total_bytes = self.total_bytes.saturating_sub(freed);
    }

    fn evict_oldest_idle(&mut self, exclude: Option<&str>) -> bool {
        let victim = self
            .buckets
            .iter()
            .filter(|(sid, b)| b.inflight == 0 && exclude.is_none_or(|ex| sid.as_str() != ex))
            .min_by_key(|(_, b)| b.last_used)
            .map(|(sid, _)| sid.clone());
        let Some(sid) = victim else {
            return false;
        };
        if let Some(removed) = self.buckets.remove(&sid) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
        }
        true
    }

    fn release(&mut self, session_id: &str, generation: u64, max_global_bytes: usize) {
        if let Some(bucket) = self.buckets.get_mut(session_id)
            && bucket.generation == generation
        {
            bucket.inflight = bucket.inflight.saturating_sub(1);
            bucket.last_used = Instant::now();
            Self::sync_bucket(bucket, &mut self.total_bytes);
        }
        if self.total_bytes > max_global_bytes {
            // 淘汰前先用各桶真实字节重算总额，避免过期/覆盖/超限拒收条目造成跨会话误驱逐。
            self.sync_all_bytes();
            while self.total_bytes > max_global_bytes && self.evict_oldest_idle(Some(session_id)) {}
        }
    }
}

/// 跨 `.await` 的桶级在途引用计数 RAII 租约：无论正常完成、出错还是调用方取消，Drop 均自动归还 `inflight`。
struct BucketLease<V: Clone> {
    pool: Arc<Mutex<PoolInner<V>>>,
    session_id: String,
    generation: u64,
    max_global_bytes: usize,
    active: bool,
}

impl<V: Clone> BucketLease<V> {
    fn release_now(&mut self) {
        if self.active {
            self.active = false;
            crate::util::lock_unpoisoned(&self.pool).release(
                &self.session_id,
                self.generation,
                self.max_global_bytes,
            );
        }
    }
}

impl<V: Clone> Drop for BucketLease<V> {
    fn drop(&mut self) {
        self.release_now();
    }
}

/// 会话级幂等池占位守卫：字段按声明顺序析构，确保先释放 `inner` 再归还 `lease`。
pub(crate) struct SessionIdempotencyGuard<V: Clone> {
    inner: Option<IdempotencyGuard<String, V>>,
    lease: BucketLease<V>,
    key_bytes: usize,
}

impl<V: Clone> SessionIdempotencyGuard<V> {
    pub(crate) fn complete(mut self, value: V, payload_bytes: usize) {
        let entry_bytes = self.key_bytes.saturating_add(payload_bytes);
        if let Some(guard) = self.inner.take() {
            guard.complete(value, entry_bytes);
        }
        self.lease.release_now();
    }
}

/// 按会话隔离的统一幂等去重池。
pub(crate) struct SessionIdempotencyPool<V: Clone> {
    pool: Arc<Mutex<PoolInner<V>>>,
    config: SessionPoolConfig,
}

type AcquiredBucket<V> = (BucketLease<V>, Arc<IdempotencyCache<String, V>>);

impl<V: Clone> SessionIdempotencyPool<V> {
    pub(crate) fn new(config: SessionPoolConfig) -> Self {
        Self {
            pool: Arc::new(Mutex::new(PoolInner::default())),
            config: SessionPoolConfig {
                max_entries: config.max_entries.max(1),
                max_per_session_bytes: config.max_per_session_bytes.max(1),
                max_inflight_per_session: config.max_inflight_per_session.max(1),
                max_sessions: config.max_sessions.max(1),
                max_global_bytes: config.max_global_bytes.max(1),
                ..config
            },
        }
    }

    fn acquire_bucket(&self, session_id: &str) -> Result<AcquiredBucket<V>, ReserveError<V>> {
        let now = Instant::now();
        let mut pool = crate::util::lock_unpoisoned(&self.pool);
        pool.purge_expired(self.config.ttl, now);
        if let Some(bucket) = pool.buckets.get_mut(session_id) {
            bucket.last_used = now;
            bucket.inflight = bucket.inflight.saturating_add(1);
            let lease = BucketLease {
                pool: Arc::clone(&self.pool),
                session_id: session_id.to_owned(),
                generation: bucket.generation,
                max_global_bytes: self.config.max_global_bytes,
                active: true,
            };
            return Ok((lease, Arc::clone(&bucket.cache)));
        }
        while pool.buckets.len() >= self.config.max_sessions {
            if !pool.evict_oldest_idle(None) {
                return Err(ReserveError::Overloaded);
            }
        }
        if pool.total_bytes >= self.config.max_global_bytes {
            pool.sync_all_bytes();
            while pool.total_bytes >= self.config.max_global_bytes && pool.evict_oldest_idle(None) {
            }
        }
        pool.next_gen = pool.next_gen.wrapping_add(1).max(1);
        let generation = pool.next_gen;
        let cache = Arc::new(IdempotencyCache::new(IdempotencyConfig {
            ttl: self.config.ttl,
            max_entries: self.config.max_entries,
            max_bytes: self.config.max_per_session_bytes,
            max_single_entry_bytes: self.config.max_per_session_bytes,
            max_inflight: self.config.max_inflight_per_session,
            reject_on_overload: true,
        }));
        pool.buckets.insert(
            session_id.to_owned(),
            SessionBucket {
                generation,
                cache: Arc::clone(&cache),
                last_used: now,
                inflight: 1,
                bytes: 0,
            },
        );
        let lease = BucketLease {
            pool: Arc::clone(&self.pool),
            session_id: session_id.to_owned(),
            generation,
            max_global_bytes: self.config.max_global_bytes,
            active: true,
        };
        Ok((lease, cache))
    }

    pub(crate) async fn reserve(
        &self,
        session_id: &str,
        request_id: &str,
        fingerprint: Option<&str>,
        key_bytes: usize,
    ) -> Result<SessionIdempotencyGuard<V>, ReserveError<V>> {
        let (lease, cache) = self.acquire_bucket(session_id)?;
        let inner = cache.reserve(request_id.to_owned(), fingerprint).await?;
        Ok(SessionIdempotencyGuard {
            inner: Some(inner),
            lease,
            key_bytes,
        })
    }

    /// 清理指定会话的已完成去重缓存并立即吊销全部在途占位。
    pub(crate) fn remove_session(&self, session_id: &str) {
        let removed = {
            let mut pool = crate::util::lock_unpoisoned(&self.pool);
            pool.buckets.remove(session_id).map(|b| {
                pool.total_bytes = pool.total_bytes.saturating_sub(b.bytes);
                b.cache
            })
        };
        if let Some(cache) = removed {
            cache.retain_keys(|_| false);
        }
    }

    /// 清空全部会话桶并吊销全部在途占位（服务停机时调用）。
    pub(crate) fn clear(&self) {
        let all: Vec<_> = {
            let mut pool = crate::util::lock_unpoisoned(&self.pool);
            pool.total_bytes = 0;
            pool.buckets.drain().map(|(_, b)| b.cache).collect()
        };
        for cache in all {
            cache.clear_completed();
        }
    }

    #[cfg(test)]
    pub(crate) fn debug_bucket_count(&self) -> usize {
        crate::util::lock_unpoisoned(&self.pool).buckets.len()
    }

    #[cfg(test)]
    pub(crate) fn debug_contains_session(&self, session_id: &str) -> bool {
        crate::util::lock_unpoisoned(&self.pool)
            .buckets
            .contains_key(session_id)
    }

    #[cfg(test)]
    pub(crate) fn debug_total_bytes(&self) -> usize {
        crate::util::lock_unpoisoned(&self.pool).total_bytes
    }

    #[cfg(test)]
    pub(crate) fn debug_session_cache_bytes(&self, session_id: &str) -> usize {
        crate::util::lock_unpoisoned(&self.pool)
            .buckets
            .get(session_id)
            .map_or(0, |b| b.cache.total_bytes())
    }

    #[cfg(test)]
    pub(crate) fn debug_inflight(&self, session_id: &str) -> usize {
        crate::util::lock_unpoisoned(&self.pool)
            .buckets
            .get(session_id)
            .map_or(0, |b| b.inflight)
    }

    #[cfg(test)]
    pub(crate) fn debug_expire_all(&self, age: Duration) {
        let mut pool = crate::util::lock_unpoisoned(&self.pool);
        if let Some(old_ts) = Instant::now().checked_sub(age) {
            for b in pool.buckets.values_mut() {
                b.last_used = old_ts;
            }
        }
        pool.purge_expired(self.config.ttl, Instant::now());
    }
}
