//! `mesh_team_spawn_child` 短期幂等去重守卫：
//! 基于 `IdempotencyCache` 原子并发占位，同时按规范化请求参数指纹校验，
//! 防止复用相同 `client_request_id` 派发不同任务被静默误拦截，或并发重试击穿重复建子会话。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use serde_json::Value;

use crate::workspace::bg_tasks::guard::{
    DEFAULT_IDEMPOTENCY_MAX_ENTRIES, DEFAULT_IDEMPOTENCY_TTL, IdempotencyCache, IdempotencyGuard,
};

const SPAWN_TOOL_NAME: &str = "mesh_team_spawn_child";
const MISMATCH_ERR: &str =
    "client_request_id 已被用于不同参数的子会话派发，请更换新的 client_request_id";

struct FingerprintEntry {
    fingerprint: String,
    expires_at: Instant,
    in_flight: bool,
}

type FingerprintMap = HashMap<(String, String), FingerprintEntry>;

pub(super) struct SpawnDedupGuard {
    inner: Option<IdempotencyGuard>,
    fingerprints: Arc<StdMutex<FingerprintMap>>,
    key: (String, String),
}

impl SpawnDedupGuard {
    pub(super) fn complete(mut self, payload: Value) {
        if let Some(guard) = self.inner.take() {
            {
                let mut map = self.fingerprints.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = map.get_mut(&self.key) {
                    entry.in_flight = false;
                    entry.expires_at = Instant::now() + DEFAULT_IDEMPOTENCY_TTL;
                }
            }
            guard.complete(payload);
        }
    }
}

impl Drop for SpawnDedupGuard {
    fn drop(&mut self) {
        if let Some(guard) = self.inner.take() {
            {
                let mut map = self.fingerprints.lock().unwrap_or_else(|e| e.into_inner());
                if map.get(&self.key).is_some_and(|entry| entry.in_flight) {
                    map.remove(&self.key);
                }
            }
            drop(guard);
        }
    }
}

#[derive(Default)]
pub(super) struct SpawnDedup {
    cache: IdempotencyCache,
    fingerprints: Arc<StdMutex<FingerprintMap>>,
}

impl SpawnDedup {
    /// 原子占位并返回执行守卫（`Ok(Ok(guard))`）或同参已去重结果（`Ok(Err(cached))`）；
    /// 若同 `client_request_id` 携带不同参数则直接报错拒绝（`Err(msg)`）。
    pub(super) async fn reserve(
        &self,
        parent_id: &str,
        request_id: &str,
        fingerprint: &str,
    ) -> Result<Result<SpawnDedupGuard, Value>, String> {
        let key = (parent_id.to_owned(), request_id.to_owned());
        self.check_fingerprint(&key, fingerprint)?;
        match self
            .cache
            .reserve(parent_id, SPAWN_TOOL_NAME, request_id)
            .await
        {
            Err(cached) => {
                self.check_fingerprint(&key, fingerprint)?;
                Ok(Err(cached))
            }
            Ok(guard) => {
                let now = Instant::now();
                let mut map = self.fingerprints.lock().unwrap_or_else(|e| e.into_inner());
                purge_expired(&mut map, now);
                if let Some(existing) = map.get(&key)
                    && existing.fingerprint != fingerprint
                {
                    drop(map);
                    drop(guard);
                    return Err(MISMATCH_ERR.to_owned());
                }
                while map.len() >= DEFAULT_IDEMPOTENCY_MAX_ENTRIES {
                    let oldest = map
                        .iter()
                        .filter(|(_, v)| !v.in_flight)
                        .min_by_key(|(_, v)| v.expires_at)
                        .map(|(k, _)| k.clone());
                    let Some(old_key) = oldest else { break };
                    map.remove(&old_key);
                }
                map.insert(
                    key.clone(),
                    FingerprintEntry {
                        fingerprint: fingerprint.to_owned(),
                        expires_at: now + DEFAULT_IDEMPOTENCY_TTL,
                        in_flight: true,
                    },
                );
                Ok(Ok(SpawnDedupGuard {
                    inner: Some(guard),
                    fingerprints: Arc::clone(&self.fingerprints),
                    key,
                }))
            }
        }
    }

    pub(super) fn remove_session(&self, parent_id: &str) {
        self.cache.remove_session(parent_id);
        self.fingerprints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(sid, _), _| sid != parent_id);
    }

    fn check_fingerprint(&self, key: &(String, String), fingerprint: &str) -> Result<(), String> {
        let now = Instant::now();
        let mut map = self.fingerprints.lock().unwrap_or_else(|e| e.into_inner());
        purge_expired(&mut map, now);
        if let Some(existing) = map.get(key)
            && existing.fingerprint != fingerprint
        {
            return Err(MISMATCH_ERR.to_owned());
        }
        Ok(())
    }
}

fn purge_expired(map: &mut FingerprintMap, now: Instant) {
    map.retain(|_, entry| entry.in_flight || entry.expires_at > now);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn dedup_rejects_mismatched_params_dedups_concurrent_same_params_and_releases_on_drop()
    -> Result<(), String> {
        let dedup = Arc::new(SpawnDedup::default());

        // 1. 失败 Drop 自动释放占位与指纹，允许同键修正重试。
        {
            let guard = dedup
                .reserve("p1", "req-1", "fp-a")
                .await?
                .map_err(|_| "首次不应命中缓存".to_owned())?;
            drop(guard);
        }

        // 2. 并发同键同参：第二路等待第一路完成后拿到 deduplicated 结果。
        let guard = dedup
            .reserve("p1", "req-1", "fp-a")
            .await?
            .map_err(|_| "释放后应重新获得守卫".to_owned())?;
        let d2 = Arc::clone(&dedup);
        let waiter = tokio::spawn(async move { d2.reserve("p1", "req-1", "fp-a").await });
        tokio::task::yield_now().await;
        // 3. 在途同键异参必须被显式报错拒绝。
        assert!(dedup.reserve("p1", "req-1", "fp-b").await.is_err());

        guard.complete(json!({ "child_id": "c-1" }));
        let hit = waiter
            .await
            .map_err(|e| e.to_string())??
            .err()
            .ok_or("并发等待者应收到去重结果")?;
        assert_eq!(hit["child_id"], "c-1");
        assert_eq!(hit["deduplicated"], true);

        // 4. 完成后同键异参仍被拒绝，同键同参返回去重结果。
        assert!(dedup.reserve("p1", "req-1", "fp-b").await.is_err());
        let again = dedup
            .reserve("p1", "req-1", "fp-a")
            .await?
            .err()
            .ok_or("已完成同参应命中去重")?;
        assert_eq!(again["deduplicated"], true);
        Ok(())
    }
}
