//! `mesh_team_spawn_child` 短期幂等去重守卫：按 `parent_id` 隔离薄包装 `crate::idempotency::IdempotencyCache`，
//! 并施加全局会话数、全局字节上限与过期空桶清理，杜绝跨父驱逐与内存 DoS。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::idempotency::{
    IdempotencyCache as CoreCache, IdempotencyConfig, IdempotencyGuard as CoreGuard, ReserveError,
};
use crate::workspace::bg_tasks::guard::{
    DEFAULT_IDEMPOTENCY_MAX_BYTES, DEFAULT_IDEMPOTENCY_MAX_ENTRIES, DEFAULT_IDEMPOTENCY_TTL,
    mark_deduplicated,
};

const MAX_INFLIGHT_RESERVATIONS: usize = 128;
const MAX_TRACKED_SESSIONS: usize = 256;
const MAX_GLOBAL_BYTES: usize = 16 * 1024 * 1024;
const MISMATCH_ERR: &str =
    "client_request_id 已被用于不同参数的子会话派发，请更换新的 client_request_id";
const OVERLOAD_ERR: &str = "并发子会话派发请求过多，请稍后重试";
const REVOKED_ERR: &str = "父会话已归档或令牌已吊销，请求已取消";

struct SessionBucket {
    generation: u64,
    cache: Arc<CoreCache<String, Value>>,
    last_used: Instant,
    inflight: usize,
    bytes: usize,
}

struct DedupPool {
    next_gen: u64,
    buckets: HashMap<String, SessionBucket>,
    total_bytes: usize,
}

impl DedupPool {
    fn new() -> Self {
        Self {
            next_gen: 0,
            buckets: HashMap::new(),
            total_bytes: 0,
        }
    }

    fn sync_bucket(bucket: &mut SessionBucket, total_bytes: &mut usize) {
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

    fn release(&mut self, parent_id: &str, generation: u64, max_global_bytes: usize) {
        if let Some(bucket) = self.buckets.get_mut(parent_id)
            && bucket.generation == generation
        {
            bucket.inflight = bucket.inflight.saturating_sub(1);
            bucket.last_used = Instant::now();
            Self::sync_bucket(bucket, &mut self.total_bytes);
        }
        if self.total_bytes > max_global_bytes {
            // 淘汰前先用各桶真实字节重算总额，避免过期/覆盖/超限拒收条目造成跨父误驱逐。
            self.sync_all_bytes();
            while self.total_bytes > max_global_bytes && self.evict_oldest_idle(Some(parent_id)) {}
        }
    }
}

pub(super) struct SpawnDedupGuard {
    inner: Option<CoreGuard<String, Value>>,
    pool: Arc<Mutex<DedupPool>>,
    parent_id: String,
    generation: u64,
    key_bytes: usize,
    max_global_bytes: usize,
    released: bool,
}

impl SpawnDedupGuard {
    /// 写入成功结果并唤醒同键并发等待者；若所属会话在途期间已被吊销，直接丢弃陈旧回写。
    pub(super) fn complete(mut self, payload: Value) {
        let entry_bytes = self
            .key_bytes
            .saturating_add(crate::util::json_serialized_len(&payload));
        if let Some(guard) = self.inner.take() {
            guard.complete(payload, entry_bytes);
        }
        self.released = true;
        crate::util::lock_unpoisoned(&self.pool).release(
            &self.parent_id,
            self.generation,
            self.max_global_bytes,
        );
    }
}

impl Drop for SpawnDedupGuard {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            crate::util::lock_unpoisoned(&self.pool).release(
                &self.parent_id,
                self.generation,
                self.max_global_bytes,
            );
        }
    }
}

pub(super) struct SpawnDedup {
    pool: Arc<Mutex<DedupPool>>,
    ttl: Duration,
    max_entries: usize,
    max_per_session_bytes: usize,
    max_sessions: usize,
    max_global_bytes: usize,
}

impl Default for SpawnDedup {
    fn default() -> Self {
        Self::with_limits(
            DEFAULT_IDEMPOTENCY_TTL,
            DEFAULT_IDEMPOTENCY_MAX_ENTRIES,
            DEFAULT_IDEMPOTENCY_MAX_BYTES,
            MAX_TRACKED_SESSIONS,
            MAX_GLOBAL_BYTES,
        )
    }
}

impl SpawnDedup {
    fn with_limits(
        ttl: Duration,
        max_entries: usize,
        max_per_session_bytes: usize,
        max_sessions: usize,
        max_global_bytes: usize,
    ) -> Self {
        Self {
            pool: Arc::new(Mutex::new(DedupPool::new())),
            ttl,
            max_entries,
            max_per_session_bytes,
            max_sessions: max_sessions.max(1),
            max_global_bytes: max_global_bytes.max(1),
        }
    }

    fn acquire_bucket(
        &self,
        parent_id: &str,
    ) -> Result<(u64, Arc<CoreCache<String, Value>>), String> {
        let now = Instant::now();
        let mut pool = crate::util::lock_unpoisoned(&self.pool);
        pool.purge_expired(self.ttl, now);
        if let Some(bucket) = pool.buckets.get_mut(parent_id) {
            bucket.last_used = now;
            bucket.inflight = bucket.inflight.saturating_add(1);
            return Ok((bucket.generation, Arc::clone(&bucket.cache)));
        }
        while pool.buckets.len() >= self.max_sessions {
            if !pool.evict_oldest_idle(None) {
                return Err(OVERLOAD_ERR.to_owned());
            }
        }
        if pool.total_bytes >= self.max_global_bytes {
            pool.sync_all_bytes();
            while pool.total_bytes >= self.max_global_bytes && pool.evict_oldest_idle(None) {}
        }
        pool.next_gen = pool.next_gen.wrapping_add(1).max(1);
        let generation = pool.next_gen;
        let cache = Arc::new(CoreCache::new(IdempotencyConfig {
            ttl: self.ttl,
            max_entries: self.max_entries,
            max_bytes: self.max_per_session_bytes,
            max_single_entry_bytes: self.max_per_session_bytes,
            max_inflight: MAX_INFLIGHT_RESERVATIONS,
            reject_on_overload: true,
        }));
        pool.buckets.insert(
            parent_id.to_owned(),
            SessionBucket {
                generation,
                cache: Arc::clone(&cache),
                last_used: now,
                inflight: 1,
                bytes: 0,
            },
        );
        Ok((generation, cache))
    }

    /// 原子占位并返回执行守卫（`Ok(Ok(guard))`）或同参已去重结果（`Ok(Err(cached))`）；
    /// 若同 `client_request_id` 携带不同参数、并发超限或会话被吊销则返回 `Err(msg)`。
    pub(super) async fn reserve(
        &self,
        parent_id: &str,
        request_id: &str,
        fingerprint: &str,
    ) -> Result<Result<SpawnDedupGuard, Value>, String> {
        let key_bytes = parent_id.len() + request_id.len() + 32;
        let (generation, cache) = self.acquire_bucket(parent_id)?;
        match cache
            .reserve(request_id.to_owned(), Some(fingerprint))
            .await
        {
            Ok(inner) => Ok(Ok(SpawnDedupGuard {
                inner: Some(inner),
                pool: Arc::clone(&self.pool),
                parent_id: parent_id.to_owned(),
                generation,
                key_bytes,
                max_global_bytes: self.max_global_bytes,
                released: false,
            })),
            Err(err) => {
                crate::util::lock_unpoisoned(&self.pool).release(
                    parent_id,
                    generation,
                    self.max_global_bytes,
                );
                match err {
                    ReserveError::Hit(val) => Ok(Err(mark_deduplicated(val))),
                    ReserveError::Conflict => Err(MISMATCH_ERR.to_owned()),
                    ReserveError::Overloaded => Err(OVERLOAD_ERR.to_owned()),
                    ReserveError::Revoked => Err(REVOKED_ERR.to_owned()),
                }
            }
        }
    }

    /// 清理指定会话的已完成去重缓存，并吊销该会话全部在途占位以阻断陈旧回写。
    pub(super) fn remove_session(&self, parent_id: &str) {
        let removed = {
            let mut pool = crate::util::lock_unpoisoned(&self.pool);
            pool.buckets.remove(parent_id).map(|b| {
                pool.total_bytes = pool.total_bytes.saturating_sub(b.bytes);
                b.cache
            })
        };
        if let Some(cache) = removed {
            cache.retain_keys(|_| false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn spawn_dedup_marks_deduplicated_and_maps_conflict_and_revoke_errors()
    -> Result<(), String> {
        let dedup = SpawnDedup::default();
        let g = dedup
            .reserve("p1", "req-1", "fp-a")
            .await?
            .map_err(|_| "首次不应命中缓存".to_owned())?;
        g.complete(json!({ "child_id": "c-1" }));
        let hit = dedup
            .reserve("p1", "req-1", "fp-a")
            .await?
            .err()
            .ok_or("同参应命中缓存")?;
        assert_eq!(hit["child_id"], "c-1");
        assert_eq!(hit["deduplicated"], true);
        assert_eq!(
            dedup.reserve("p1", "req-1", "fp-b").await.err().as_deref(),
            Some(MISMATCH_ERR)
        );
        dedup.remove_session("p1");
        assert!(dedup.reserve("p1", "req-1", "fp-b").await?.is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn spawn_dedup_isolates_sessions_and_enforces_global_session_and_byte_caps()
    -> Result<(), String> {
        let dedup = SpawnDedup::with_limits(Duration::from_secs(300), 4, 1024, 3, 2048);
        let vg = dedup
            .reserve("victim", "keep", "fp-v")
            .await?
            .map_err(|_| "首次应成功".to_owned())?;
        vg.complete(json!({ "child_id": "c-v" }));

        for i in 0..20 {
            let key = format!("noise-{i}");
            if let Ok(ng) = dedup.reserve("noisy", &key, "fp-n").await? {
                ng.complete(json!({ "child_id": format!("c-{i}") }));
            }
        }
        assert!(
            dedup.reserve("victim", "keep", "fp-v").await?.is_err(),
            "噪音父会话不得驱逐受害者父会话的幂等键"
        );

        let g2 = dedup
            .reserve("p2", "r2", "fp-2")
            .await?
            .map_err(|_| "p2 应成功".to_owned())?;
        g2.complete(json!({ "child_id": "c-2" }));
        // 超过 max_sessions=3 时淘汰最久未使用的空闲桶（noisy）。
        let g3 = dedup
            .reserve("p3", "r3", "fp-3")
            .await?
            .map_err(|_| "p3 应成功".to_owned())?;
        g3.complete(json!({ "child_id": "c-3" }));
        assert!(crate::util::lock_unpoisoned(&dedup.pool).buckets.len() <= 3);
        assert!(
            !crate::util::lock_unpoisoned(&dedup.pool)
                .buckets
                .contains_key("noisy")
        );

        // 过期空桶自动清理。
        {
            let mut pool = crate::util::lock_unpoisoned(&dedup.pool);
            if let Some(old_ts) = Instant::now().checked_sub(Duration::from_secs(301)) {
                for b in pool.buckets.values_mut() {
                    b.last_used = old_ts;
                }
            }
            pool.purge_expired(Duration::from_secs(300), Instant::now());
            assert!(pool.buckets.is_empty());
            assert_eq!(pool.total_bytes, 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn dedup_pool_byte_ledger_stays_accurate_on_overwrite_lru_and_oversized()
    -> Result<(), String> {
        let dedup = SpawnDedup::with_limits(Duration::from_secs(300), 2, 128, 8, 256);
        let g_big = dedup
            .reserve("p1", "big", "fp-big")
            .await?
            .map_err(|_| "首次应成功".to_owned())?;
        g_big.complete(json!({ "blob": "x".repeat(400) }));
        assert_eq!(crate::util::lock_unpoisoned(&dedup.pool).total_bytes, 0);

        let g1 = dedup
            .reserve("p1", "k1", "fp-1")
            .await?
            .map_err(|_| "k1 应成功".to_owned())?;
        g1.complete(json!({ "id": "1" }));
        let first_bytes = crate::util::lock_unpoisoned(&dedup.pool).total_bytes;
        assert!(first_bytes > 0);

        let g2 = dedup
            .reserve("p1", "k2", "fp-2")
            .await?
            .map_err(|_| "k2 应成功".to_owned())?;
        g2.complete(json!({ "id": "2" }));
        let g3 = dedup
            .reserve("p1", "k3", "fp-3")
            .await?
            .map_err(|_| "k3 应成功".to_owned())?;
        g3.complete(json!({ "id": "3" }));
        let pool = crate::util::lock_unpoisoned(&dedup.pool);
        assert_eq!(pool.total_bytes, pool.buckets["p1"].cache.total_bytes());
        assert!(pool.total_bytes <= 128);
        Ok(())
    }
}
