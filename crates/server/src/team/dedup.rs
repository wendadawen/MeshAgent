//! `mesh_team_spawn_child` 短期幂等去重守卫：
//! 将参数指纹、LRU 缓存、字节上限、并发在途占位与会话吊销统一收拢进单锁状态机，
//! 杜绝独立指纹表与去重缓存分裂导致的误去重、无界增长或在途请求陈旧回写。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::workspace::bg_tasks::guard::{
    DEFAULT_IDEMPOTENCY_MAX_BYTES, DEFAULT_IDEMPOTENCY_MAX_ENTRIES, DEFAULT_IDEMPOTENCY_TTL,
};

const MAX_INFLIGHT_RESERVATIONS: usize = 128;
const MISMATCH_ERR: &str =
    "client_request_id 已被用于不同参数的子会话派发，请更换新的 client_request_id";
const OVERLOAD_ERR: &str = "并发子会话派发请求过多，请稍后重试";

type DedupKey = (String, String);
type FingerprintDigest = [u8; 32];

#[derive(Clone)]
enum InFlightOutcome {
    Pending,
    Completed(Value),
    Revoked,
}

struct CompletedEntry {
    key: DedupKey,
    fingerprint: FingerprintDigest,
    value: Value,
    bytes: usize,
    expires_at: Instant,
}

struct InFlightEntry {
    token: u64,
    fingerprint: FingerprintDigest,
    tx: watch::Sender<InFlightOutcome>,
}

#[derive(Default)]
struct DedupState {
    next_token: u64,
    entries: VecDeque<CompletedEntry>,
    total_bytes: usize,
    in_flight: HashMap<DedupKey, InFlightEntry>,
}

impl DedupState {
    fn purge_expired(&mut self, now: Instant) {
        let mut retained_bytes = 0usize;
        self.entries.retain(|entry| {
            let alive = entry.expires_at > now;
            if alive {
                retained_bytes += entry.bytes;
            }
            alive
        });
        self.total_bytes = retained_bytes;
    }

    /// 查询已完成缓存：同键异参报错；同键同参刷新 LRU 顺序并标记 `deduplicated: true`。
    fn get_completed(
        &mut self,
        key: &DedupKey,
        fingerprint: &FingerprintDigest,
        now: Instant,
    ) -> Result<Option<Value>, String> {
        self.purge_expired(now);
        let Some(pos) = self.entries.iter().position(|entry| entry.key == *key) else {
            return Ok(None);
        };
        if self.entries[pos].fingerprint != *fingerprint {
            return Err(MISMATCH_ERR.to_owned());
        }
        let Some(entry) = self.entries.remove(pos) else {
            return Ok(None);
        };
        let out = mark_deduplicated(entry.value.clone());
        self.entries.push_back(entry);
        Ok(Some(out))
    }

    fn insert_completed(
        &mut self,
        key: DedupKey,
        fingerprint: FingerprintDigest,
        value: Value,
        limits: &DedupLimits,
        now: Instant,
    ) {
        self.purge_expired(now);
        let entry_bytes = estimate_entry_bytes(&key, &value);
        if entry_bytes > limits.max_bytes {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|e| e.key == key)
            && let Some(old) = self.entries.remove(pos)
        {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        while self.entries.len() >= limits.max_entries
            || self.total_bytes.saturating_add(entry_bytes) > limits.max_bytes
        {
            let Some(evicted) = self.entries.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
        self.entries.push_back(CompletedEntry {
            key,
            fingerprint,
            value,
            bytes: entry_bytes,
            expires_at: now + limits.ttl,
        });
    }
}

#[derive(Clone, Copy)]
struct DedupLimits {
    ttl: Duration,
    max_entries: usize,
    max_bytes: usize,
    max_inflight: usize,
}

impl Default for DedupLimits {
    fn default() -> Self {
        Self {
            ttl: DEFAULT_IDEMPOTENCY_TTL,
            max_entries: DEFAULT_IDEMPOTENCY_MAX_ENTRIES,
            max_bytes: DEFAULT_IDEMPOTENCY_MAX_BYTES,
            max_inflight: MAX_INFLIGHT_RESERVATIONS,
        }
    }
}

fn fingerprint_digest(fingerprint: &str) -> FingerprintDigest {
    Sha256::digest(fingerprint.as_bytes()).into()
}

fn estimate_entry_bytes(key: &DedupKey, value: &Value) -> usize {
    let payload = serde_json::to_vec(value).map(|v| v.len()).unwrap_or(0);
    key.0.len() + key.1.len() + std::mem::size_of::<FingerprintDigest>() + payload
}

fn mark_deduplicated(mut value: Value) -> Value {
    if let Some(obj) = value.as_object_mut() {
        obj.insert("deduplicated".to_owned(), Value::Bool(true));
    }
    value
}

pub(super) struct SpawnDedupGuard {
    state: Arc<StdMutex<DedupState>>,
    limits: DedupLimits,
    key: Option<DedupKey>,
    token: u64,
}

impl SpawnDedupGuard {
    /// 写入成功结果并唤醒同键并发等待者；若所属会话在途期间已被吊销，直接丢弃陈旧回写。
    pub(super) fn complete(mut self, payload: Value) {
        let Some(key) = self.key.take() else { return };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let matches_live = st
            .in_flight
            .get(&key)
            .is_some_and(|entry| entry.token == self.token);
        if !matches_live {
            return;
        }
        let Some(entry) = st.in_flight.remove(&key) else {
            return;
        };
        st.insert_completed(
            key,
            entry.fingerprint,
            payload.clone(),
            &self.limits,
            Instant::now(),
        );
        let _ = entry.tx.send(InFlightOutcome::Completed(payload));
    }
}

impl Drop for SpawnDedupGuard {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else { return };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st
            .in_flight
            .get(&key)
            .is_some_and(|entry| entry.token == self.token)
        {
            st.in_flight.remove(&key);
        }
    }
}

pub(super) struct SpawnDedup {
    state: Arc<StdMutex<DedupState>>,
    limits: DedupLimits,
}

impl Default for SpawnDedup {
    fn default() -> Self {
        Self::with_limits(DedupLimits::default())
    }
}

impl SpawnDedup {
    fn with_limits(limits: DedupLimits) -> Self {
        Self {
            state: Arc::new(StdMutex::new(DedupState::default())),
            limits: DedupLimits {
                ttl: limits.ttl,
                max_entries: limits.max_entries.max(1),
                max_bytes: limits.max_bytes.max(1),
                max_inflight: limits.max_inflight.max(1),
            },
        }
    }

    /// 原子占位并返回执行守卫（`Ok(Ok(guard))`）或同参已去重结果（`Ok(Err(cached))`）；
    /// 若同 `client_request_id` 携带不同参数或并发占位超限则直接报错拒绝（`Err(msg)`）。
    pub(super) async fn reserve(
        &self,
        parent_id: &str,
        request_id: &str,
        fingerprint: &str,
    ) -> Result<Result<SpawnDedupGuard, Value>, String> {
        let key = (parent_id.to_owned(), request_id.to_owned());
        let fp = fingerprint_digest(fingerprint);
        loop {
            let mut waiter = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(hit) = st.get_completed(&key, &fp, Instant::now())? {
                    return Ok(Err(hit));
                }
                if let Some(existing) = st.in_flight.get(&key) {
                    if existing.fingerprint != fp {
                        return Err(MISMATCH_ERR.to_owned());
                    }
                    existing.tx.subscribe()
                } else {
                    if st.in_flight.len() >= self.limits.max_inflight {
                        return Err(OVERLOAD_ERR.to_owned());
                    }
                    st.next_token = st.next_token.wrapping_add(1).max(1);
                    let token = st.next_token;
                    let (tx, _) = watch::channel(InFlightOutcome::Pending);
                    st.in_flight.insert(
                        key.clone(),
                        InFlightEntry {
                            token,
                            fingerprint: fp,
                            tx,
                        },
                    );
                    return Ok(Ok(SpawnDedupGuard {
                        state: Arc::clone(&self.state),
                        limits: self.limits,
                        key: Some(key),
                        token,
                    }));
                }
            };
            if waiter.changed().await.is_ok() {
                match waiter.borrow().clone() {
                    InFlightOutcome::Completed(val) => return Ok(Err(mark_deduplicated(val))),
                    InFlightOutcome::Revoked => {
                        return Err("父会话已归档或令牌已吊销，请求已取消".to_owned());
                    }
                    InFlightOutcome::Pending => {}
                }
            }
        }
    }

    /// 清理指定会话的已完成去重缓存，并吊销该会话全部在途占位以阻断陈旧回写。
    pub(super) fn remove_session(&self, parent_id: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut retained_bytes = 0usize;
        st.entries.retain(|entry| {
            let keep = entry.key.0 != parent_id;
            if keep {
                retained_bytes += entry.bytes;
            }
            keep
        });
        st.total_bytes = retained_bytes;

        let revoked_keys: Vec<DedupKey> = st
            .in_flight
            .keys()
            .filter(|(sid, _)| sid == parent_id)
            .cloned()
            .collect();
        for key in revoked_keys {
            if let Some(entry) = st.in_flight.remove(&key) {
                let _ = entry.tx.send(InFlightOutcome::Revoked);
            }
        }
    }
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

    #[tokio::test]
    async fn hot_key_renews_lru_with_its_fingerprint_intact() -> Result<(), String> {
        let dedup = SpawnDedup::with_limits(DedupLimits {
            ttl: Duration::from_secs(60),
            max_entries: 2,
            max_bytes: DEFAULT_IDEMPOTENCY_MAX_BYTES,
            max_inflight: 4,
        });
        dedup
            .reserve("p1", "hot", "fp-hot")
            .await?
            .map_err(|_| "hot 应占位")?
            .complete(json!({"child_id": "c-hot"}));
        dedup
            .reserve("p1", "cold", "fp-cold")
            .await?
            .map_err(|_| "cold 应占位")?
            .complete(json!({"child_id": "c-cold"}));
        // 命中 hot 刷新 LRU：cold 成为最旧条目。
        let hit = dedup
            .reserve("p1", "hot", "fp-hot")
            .await?
            .err()
            .ok_or("hot 应命中")?;
        assert_eq!(hit["child_id"], "c-hot");
        // 插入第 3 条挤出 cold，hot 及其指纹必须完整保留。
        dedup
            .reserve("p1", "new", "fp-new")
            .await?
            .map_err(|_| "new 应占位")?
            .complete(json!({"child_id": "c-new"}));
        assert!(dedup.reserve("p1", "hot", "fp-wrong").await.is_err());
        let still_hot = dedup
            .reserve("p1", "hot", "fp-hot")
            .await?
            .err()
            .ok_or("hot 不应被挤出")?;
        assert_eq!(still_hot["child_id"], "c-hot");
        Ok(())
    }

    #[tokio::test]
    async fn remove_session_revokes_inflight_and_blocks_stale_writeback() -> Result<(), String> {
        let dedup = Arc::new(SpawnDedup::default());
        let guard = dedup
            .reserve("p1", "req-1", "fp-a")
            .await?
            .map_err(|_| "应获得占位")?;
        let d2 = Arc::clone(&dedup);
        let waiter = tokio::spawn(async move { d2.reserve("p1", "req-1", "fp-a").await });
        tokio::task::yield_now().await;

        dedup.remove_session("p1");
        // 并发等待者立即收到吊销错误，不挂死。
        assert!(waiter.await.map_err(|e| e.to_string())?.is_err());
        // 陈旧守卫完成后不得回写缓存。
        guard.complete(json!({ "child_id": "stale" }));
        // 后续同键（即使异参）不再看到陈旧结果或旧指纹。
        let fresh = dedup
            .reserve("p1", "req-1", "fp-b")
            .await?
            .map_err(|_| "吊销后不应命中陈旧缓存".to_owned())?;
        fresh.complete(json!({ "child_id": "fresh" }));
        let hit = dedup
            .reserve("p1", "req-1", "fp-b")
            .await?
            .err()
            .ok_or("新结果应正常入缓存")?;
        assert_eq!(hit["child_id"], "fresh");
        Ok(())
    }

    #[tokio::test]
    async fn inflight_cap_rejects_overflow_without_evicting_active_fingerprints()
    -> Result<(), String> {
        let dedup = SpawnDedup::with_limits(DedupLimits {
            ttl: Duration::from_secs(60),
            max_entries: 4,
            max_bytes: DEFAULT_IDEMPOTENCY_MAX_BYTES,
            max_inflight: 2,
        });
        let g1 = dedup
            .reserve("p1", "k1", "fp-1")
            .await?
            .map_err(|_| "k1 应占位")?;
        let g2 = dedup
            .reserve("p1", "k2", "fp-2")
            .await?
            .map_err(|_| "k2 应占位")?;
        // 满额时第 3 个新键直接被拒绝，且不得破坏 k1/k2 的在途指纹保护。
        assert!(dedup.reserve("p1", "k3", "fp-3").await.is_err());
        assert!(dedup.reserve("p1", "k1", "fp-wrong").await.is_err());
        drop(g1);
        drop(g2);
        // 释放后可正常占位。
        let _g3 = dedup
            .reserve("p1", "k3", "fp-3")
            .await?
            .map_err(|_| "释放后 k3 应占位")?;
        Ok(())
    }
}
