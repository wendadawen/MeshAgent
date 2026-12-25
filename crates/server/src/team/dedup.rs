//! `mesh_team_spawn_child` 短期幂等去重守卫：薄包装 `crate::idempotency::IdempotencyCache`。

use serde_json::Value;

use crate::idempotency::{
    IdempotencyCache as CoreCache, IdempotencyConfig, IdempotencyGuard as CoreGuard, ReserveError,
};
use crate::workspace::bg_tasks::guard::{
    DEFAULT_IDEMPOTENCY_MAX_BYTES, DEFAULT_IDEMPOTENCY_MAX_ENTRIES, DEFAULT_IDEMPOTENCY_TTL,
    mark_deduplicated,
};

const MAX_INFLIGHT_RESERVATIONS: usize = 128;
const MISMATCH_ERR: &str =
    "client_request_id 已被用于不同参数的子会话派发，请更换新的 client_request_id";
const OVERLOAD_ERR: &str = "并发子会话派发请求过多，请稍后重试";
const REVOKED_ERR: &str = "父会话已归档或令牌已吊销，请求已取消";

type DedupKey = (String, String);

pub(super) struct SpawnDedupGuard {
    inner: CoreGuard<DedupKey, Value>,
    key_bytes: usize,
}

impl SpawnDedupGuard {
    /// 写入成功结果并唤醒同键并发等待者；若所属会话在途期间已被吊销，直接丢弃陈旧回写。
    pub(super) fn complete(self, payload: Value) {
        let payload_bytes = crate::util::json_serialized_len(&payload);
        self.inner
            .complete(payload, self.key_bytes.saturating_add(payload_bytes));
    }
}

pub(super) struct SpawnDedup {
    inner: CoreCache<DedupKey, Value>,
}

impl Default for SpawnDedup {
    fn default() -> Self {
        Self {
            inner: CoreCache::new(IdempotencyConfig {
                ttl: DEFAULT_IDEMPOTENCY_TTL,
                max_entries: DEFAULT_IDEMPOTENCY_MAX_ENTRIES,
                max_bytes: DEFAULT_IDEMPOTENCY_MAX_BYTES,
                max_single_entry_bytes: DEFAULT_IDEMPOTENCY_MAX_BYTES,
                max_inflight: MAX_INFLIGHT_RESERVATIONS,
                reject_on_overload: true,
            }),
        }
    }
}

impl SpawnDedup {
    /// 原子占位并返回执行守卫（`Ok(Ok(guard))`）或同参已去重结果（`Ok(Err(cached))`）；
    /// 若同 `client_request_id` 携带不同参数、并发超限或会话被吊销则返回 `Err(msg)`。
    pub(super) async fn reserve(
        &self,
        parent_id: &str,
        request_id: &str,
        fingerprint: &str,
    ) -> Result<Result<SpawnDedupGuard, Value>, String> {
        let key_bytes = parent_id.len() + request_id.len() + 32;
        let key = (parent_id.to_owned(), request_id.to_owned());
        match self.inner.reserve(key, Some(fingerprint)).await {
            Ok(inner) => Ok(Ok(SpawnDedupGuard { inner, key_bytes })),
            Err(ReserveError::Hit(val)) => Ok(Err(mark_deduplicated(val))),
            Err(ReserveError::Conflict) => Err(MISMATCH_ERR.to_owned()),
            Err(ReserveError::Overloaded) => Err(OVERLOAD_ERR.to_owned()),
            Err(ReserveError::Revoked) => Err(REVOKED_ERR.to_owned()),
        }
    }

    /// 清理指定会话的已完成去重缓存，并吊销该会话全部在途占位以阻断陈旧回写。
    pub(super) fn remove_session(&self, parent_id: &str) {
        self.inner.retain_keys(|(sid, _)| sid != parent_id);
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
}
