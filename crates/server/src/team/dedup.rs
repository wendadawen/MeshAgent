//! `mesh_team_spawn_child` 短期幂等去重守卫：委托 `crate::idempotency::SessionIdempotencyPool`，
//! 具备跨会话隔离、全局限额与取消安全 RAII 租约。

use std::time::Duration;

use serde_json::Value;

use crate::idempotency::{
    ReserveError, SessionIdempotencyGuard, SessionIdempotencyPool, SessionPoolConfig,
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

pub(super) struct SpawnDedupGuard(SessionIdempotencyGuard<Value>);

impl SpawnDedupGuard {
    /// 写入成功结果并唤醒同键并发等待者；若所属会话在途期间已被吊销，直接丢弃陈旧回写。
    pub(super) fn complete(self, payload: Value) {
        let payload_bytes = crate::util::json_serialized_len(&payload);
        self.0.complete(payload, payload_bytes);
    }
}

pub(super) struct SpawnDedup(SessionIdempotencyPool<Value>);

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
        Self(SessionIdempotencyPool::new(SessionPoolConfig {
            ttl,
            max_entries,
            max_per_session_bytes,
            max_inflight_per_session: MAX_INFLIGHT_RESERVATIONS,
            max_sessions,
            max_global_bytes,
        }))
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
        match self
            .0
            .reserve(parent_id, request_id, Some(fingerprint), key_bytes)
            .await
        {
            Ok(guard) => Ok(Ok(SpawnDedupGuard(guard))),
            Err(ReserveError::Hit(val)) => Ok(Err(mark_deduplicated(val))),
            Err(ReserveError::Conflict) => Err(MISMATCH_ERR.to_owned()),
            Err(ReserveError::Overloaded) => Err(OVERLOAD_ERR.to_owned()),
            Err(ReserveError::Revoked) => Err(REVOKED_ERR.to_owned()),
        }
    }

    /// 清理指定会话的已完成去重缓存，并吊销该会话全部在途占位以阻断陈旧回写。
    pub(super) fn remove_session(&self, parent_id: &str) {
        self.0.remove_session(parent_id);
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
        let g3 = dedup
            .reserve("p3", "r3", "fp-3")
            .await?
            .map_err(|_| "p3 应成功".to_owned())?;
        g3.complete(json!({ "child_id": "c-3" }));
        assert!(dedup.0.debug_bucket_count() <= 3);
        assert!(!dedup.0.debug_contains_session("noisy"));

        dedup.0.debug_expire_all(Duration::from_secs(301));
        assert_eq!(dedup.0.debug_bucket_count(), 0);
        assert_eq!(dedup.0.debug_total_bytes(), 0);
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
        assert_eq!(dedup.0.debug_total_bytes(), 0);

        let g1 = dedup
            .reserve("p1", "k1", "fp-1")
            .await?
            .map_err(|_| "k1 应成功".to_owned())?;
        g1.complete(json!({ "id": "1" }));
        assert!(dedup.0.debug_total_bytes() > 0);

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
        assert_eq!(
            dedup.0.debug_total_bytes(),
            dedup.0.debug_session_cache_bytes("p1")
        );
        assert!(dedup.0.debug_total_bytes() <= 128);
        Ok(())
    }
}
