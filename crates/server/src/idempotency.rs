//! 通用有界内存幂等去重状态机：单锁维护 LRU 完成缓存、字节上限、TTL、可选参数指纹与并发在途占位。
//!
//! 供 `gateway`、`workspace/bg_tasks` 与 `team` 共享，消除三套同构状态机重复实现。

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::sync::watch;

type FingerprintDigest = [u8; 32];

/// 通用幂等缓存限额与超载策略。
#[derive(Debug, Clone, Copy)]
pub(crate) struct IdempotencyConfig {
    pub ttl: Duration,
    pub max_entries: usize,
    pub max_bytes: usize,
    pub max_single_entry_bytes: usize,
    pub max_inflight: usize,
    /// 为 `true` 时在途占位超限直接返回 `ReserveError::Overloaded`；否则降级为不缓存直通执行。
    pub reject_on_overload: bool,
}

/// 幂等占位未获得执行权时的返回原因。
#[derive(Debug)]
pub(crate) enum ReserveError<V> {
    /// 已命中完成记录或等待在途主请求完成拿到结果。
    Hit(V),
    /// 同一幂等键被不同参数指纹占用。
    Conflict,
    /// 并发在途占位达到上限且开启了超载拒绝。
    Overloaded,
    /// 在途占位等待期间被显式吊销（如会话归档/令牌失效）。
    Revoked,
}

#[derive(Clone)]
enum InFlightOutcome<V> {
    Pending,
    Completed(V),
    Revoked,
}

struct CompletedEntry<K, V> {
    key: K,
    fingerprint: Option<FingerprintDigest>,
    value: V,
    bytes: usize,
    expires_at: Instant,
}

struct InFlightEntry<V> {
    token: u64,
    fingerprint: Option<FingerprintDigest>,
    tx: watch::Sender<InFlightOutcome<V>>,
}

struct CacheState<K, V> {
    next_token: u64,
    entries: VecDeque<CompletedEntry<K, V>>,
    total_bytes: usize,
    in_flight: HashMap<K, InFlightEntry<V>>,
}

impl<K, V> Default for CacheState<K, V> {
    fn default() -> Self {
        Self {
            next_token: 0,
            entries: VecDeque::new(),
            total_bytes: 0,
            in_flight: HashMap::new(),
        }
    }
}

impl<K: Eq + Hash, V: Clone> CacheState<K, V> {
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

    fn get_completed(
        &mut self,
        key: &K,
        fingerprint: Option<FingerprintDigest>,
        now: Instant,
    ) -> Result<Option<V>, ()> {
        self.purge_expired(now);
        let Some(pos) = self.entries.iter().position(|entry| entry.key == *key) else {
            return Ok(None);
        };
        if self.entries[pos].fingerprint != fingerprint {
            return Err(());
        }
        let Some(entry) = self.entries.remove(pos) else {
            return Ok(None);
        };
        let out = entry.value.clone();
        self.entries.push_back(entry);
        Ok(Some(out))
    }

    fn insert_completed(
        &mut self,
        key: K,
        fingerprint: Option<FingerprintDigest>,
        value: V,
        entry_bytes: usize,
        config: &IdempotencyConfig,
        now: Instant,
    ) {
        self.purge_expired(now);
        if entry_bytes > config.max_single_entry_bytes || entry_bytes > config.max_bytes {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|e| e.key == key)
            && let Some(old) = self.entries.remove(pos)
        {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        while self.entries.len() >= config.max_entries
            || self.total_bytes.saturating_add(entry_bytes) > config.max_bytes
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
            expires_at: now + config.ttl,
        });
    }
}

fn fingerprint_digest(raw: Option<&str>) -> Option<FingerprintDigest> {
    raw.map(|s| Sha256::digest(s.as_bytes()).into())
}

/// 并发在途占位守卫：成功时调用 [`Self::complete`] 封存并唤醒等待者；失败或取消时 Drop 自动释放占位。
pub(crate) struct IdempotencyGuard<K: Eq + Hash, V: Clone> {
    state: Arc<Mutex<CacheState<K, V>>>,
    config: IdempotencyConfig,
    key: Option<K>,
    token: u64,
}

impl<K: Eq + Hash, V: Clone> IdempotencyGuard<K, V> {
    /// 写入成功结果并唤醒同键并发等待者；若占位在途期间已被吊销，直接忽略陈旧回写。
    pub(crate) fn complete(mut self, value: V, entry_bytes: usize) {
        let Some(key) = self.key.take() else { return };
        let mut st = crate::util::lock_unpoisoned(&self.state);
        if !st
            .in_flight
            .get(&key)
            .is_some_and(|entry| entry.token == self.token)
        {
            return;
        }
        let Some(entry) = st.in_flight.remove(&key) else {
            return;
        };
        st.insert_completed(
            key,
            entry.fingerprint,
            value.clone(),
            entry_bytes,
            &self.config,
            Instant::now(),
        );
        let _ = entry.tx.send(InFlightOutcome::Completed(value));
    }
}

impl<K: Eq + Hash, V: Clone> Drop for IdempotencyGuard<K, V> {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else { return };
        let mut st = crate::util::lock_unpoisoned(&self.state);
        if st
            .in_flight
            .get(&key)
            .is_some_and(|entry| entry.token == self.token)
        {
            st.in_flight.remove(&key);
        }
    }
}

/// 通用有界内存 LRU 幂等缓存。
pub(crate) struct IdempotencyCache<K: Eq + Hash, V: Clone> {
    config: IdempotencyConfig,
    state: Arc<Mutex<CacheState<K, V>>>,
}

impl<K: Eq + Hash + Clone, V: Clone> IdempotencyCache<K, V> {
    pub(crate) fn new(config: IdempotencyConfig) -> Self {
        Self {
            config: IdempotencyConfig {
                max_entries: config.max_entries.max(1),
                max_bytes: config.max_bytes.max(1),
                max_single_entry_bytes: config.max_single_entry_bytes.max(1),
                max_inflight: config.max_inflight.max(1),
                ..config
            },
            state: Arc::new(Mutex::new(CacheState::default())),
        }
    }

    /// 原子占位：命中完成记录返回 `Err(Hit)`，异参返回 `Err(Conflict)`，同键在途则等待其结果，否则返回执行守卫。
    pub(crate) async fn reserve(
        &self,
        key: K,
        fingerprint: Option<&str>,
    ) -> Result<IdempotencyGuard<K, V>, ReserveError<V>> {
        let fp = fingerprint_digest(fingerprint);
        loop {
            let mut waiter = {
                let mut st = crate::util::lock_unpoisoned(&self.state);
                match st.get_completed(&key, fp, Instant::now()) {
                    Ok(Some(hit)) => return Err(ReserveError::Hit(hit)),
                    Err(()) => return Err(ReserveError::Conflict),
                    Ok(None) => {}
                }
                if let Some(existing) = st.in_flight.get(&key) {
                    if existing.fingerprint != fp {
                        return Err(ReserveError::Conflict);
                    }
                    existing.tx.subscribe()
                } else if st.in_flight.len() >= self.config.max_inflight {
                    if self.config.reject_on_overload {
                        return Err(ReserveError::Overloaded);
                    }
                    return Ok(IdempotencyGuard {
                        state: Arc::clone(&self.state),
                        config: self.config,
                        key: None,
                        token: 0,
                    });
                } else {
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
                    return Ok(IdempotencyGuard {
                        state: Arc::clone(&self.state),
                        config: self.config,
                        key: Some(key),
                        token,
                    });
                }
            };
            if waiter.changed().await.is_ok() {
                match waiter.borrow().clone() {
                    InFlightOutcome::Completed(val) => return Err(ReserveError::Hit(val)),
                    InFlightOutcome::Revoked => return Err(ReserveError::Revoked),
                    InFlightOutcome::Pending => {}
                }
            }
        }
    }

    /// 清理已过期条目后返回当前完成缓存真实占用的总字节数。
    pub(crate) fn total_bytes(&self) -> usize {
        let mut st = crate::util::lock_unpoisoned(&self.state);
        st.purge_expired(Instant::now());
        st.total_bytes
    }

    /// 仅保留满足 `keep` 的键：清理已完成缓存并吊销不满足条件的在途占位（立即唤醒等待者并阻断陈旧回写）。
    pub(crate) fn retain_keys(&self, keep: impl Fn(&K) -> bool) {
        let mut st = crate::util::lock_unpoisoned(&self.state);
        let mut retained_bytes = 0usize;
        st.entries.retain(|entry| {
            let ok = keep(&entry.key);
            if ok {
                retained_bytes += entry.bytes;
            }
            ok
        });
        st.total_bytes = retained_bytes;

        let revoked: Vec<K> = st.in_flight.keys().filter(|k| !keep(k)).cloned().collect();
        for key in revoked {
            if let Some(entry) = st.in_flight.remove(&key) {
                let _ = entry.tx.send(InFlightOutcome::Revoked);
            }
        }
    }

    /// 清空全部已完成缓存并吊销全部在途占位（立即唤醒等待者并阻断陈旧回写）。
    pub(crate) fn clear_completed(&self) {
        self.retain_keys(|_| false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(
        ttl_secs: u64,
        max_entries: usize,
        max_bytes: usize,
        max_single: usize,
        max_inflight: usize,
        reject_on_overload: bool,
    ) -> IdempotencyConfig {
        IdempotencyConfig {
            ttl: Duration::from_secs(ttl_secs),
            max_entries,
            max_bytes,
            max_single_entry_bytes: max_single,
            max_inflight,
            reject_on_overload,
        }
    }

    #[test]
    fn lru_ttl_and_byte_limits_work_together() {
        let cache = IdempotencyCache::<String, String>::new(cfg(300, 2, 80, 60, 8, false));
        let t0 = Instant::now();
        let mut st = crate::util::lock_unpoisoned(&cache.state);
        st.insert_completed("k1".into(), None, "v1".into(), 30, &cache.config, t0);
        st.insert_completed("k2".into(), None, "v2".into(), 30, &cache.config, t0);
        // 命中 k1 刷新 LRU 顺序，新增 k3 应淘汰 k2。
        assert_eq!(
            st.get_completed(&"k1".into(), None, t0 + Duration::from_secs(10)),
            Ok(Some("v1".into()))
        );
        st.insert_completed(
            "k3".into(),
            None,
            "v3".into(),
            30,
            &cache.config,
            t0 + Duration::from_secs(20),
        );
        assert_eq!(
            st.get_completed(&"k2".into(), None, t0 + Duration::from_secs(21)),
            Ok(None)
        );
        assert_eq!(
            st.get_completed(&"k1".into(), None, t0 + Duration::from_secs(21)),
            Ok(Some("v1".into()))
        );
        // 超单条上限不入缓存。
        st.insert_completed("big".into(), None, "x".into(), 61, &cache.config, t0);
        assert_eq!(st.get_completed(&"big".into(), None, t0), Ok(None));
        // 超过 TTL 自动失效。
        assert_eq!(
            st.get_completed(&"k1".into(), None, t0 + Duration::from_secs(301)),
            Ok(None)
        );
    }

    #[tokio::test]
    async fn concurrent_fingerprint_drop_revoke_and_overload() {
        let cache = Arc::new(IdempotencyCache::<(String, String), String>::new(cfg(
            60, 4, 1024, 512, 2, true,
        )));

        // 1. 失败 Drop 释放占位；在途同键异参报错；同键同参共享结果。
        let g1 = cache
            .reserve(("p1".into(), "k1".into()), Some("fp-a"))
            .await
            .ok()
            .unwrap();
        assert!(matches!(
            cache
                .reserve(("p1".into(), "k1".into()), Some("fp-b"))
                .await,
            Err(ReserveError::Conflict)
        ));
        let mut next = std::pin::pin!(cache.reserve(("p1".into(), "k1".into()), Some("fp-a")));
        assert!(futures_util::poll!(&mut next).is_pending());
        drop(g1);
        let g2 = tokio::time::timeout(Duration::from_secs(1), next)
            .await
            .unwrap()
            .ok()
            .unwrap();
        let mut waiter = std::pin::pin!(cache.reserve(("p1".into(), "k1".into()), Some("fp-a")));
        assert!(futures_util::poll!(&mut waiter).is_pending());
        g2.complete("ok-1".into(), 16);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), waiter).await.unwrap(),
            Err(ReserveError::Hit(ref v)) if v == "ok-1"
        ));
        assert!(matches!(
            cache
                .reserve(("p1".into(), "k1".into()), Some("fp-b"))
                .await,
            Err(ReserveError::Conflict)
        ));

        // 2. 在途满额触发 Overloaded，且不破坏已有占位。
        let a = cache
            .reserve(("p2".into(), "a".into()), Some("fa"))
            .await
            .ok()
            .unwrap();
        let b = cache
            .reserve(("p2".into(), "b".into()), Some("fb"))
            .await
            .ok()
            .unwrap();
        assert!(matches!(
            cache.reserve(("p2".into(), "c".into()), Some("fc")).await,
            Err(ReserveError::Overloaded)
        ));
        assert!(matches!(
            cache
                .reserve(("p2".into(), "a".into()), Some("wrong"))
                .await,
            Err(ReserveError::Conflict)
        ));

        // 3. retain_keys 吊销在途占位、唤醒等待者并阻断陈旧回写。
        let c2 = Arc::clone(&cache);
        let revoked_waiter =
            tokio::spawn(async move { c2.reserve(("p2".into(), "a".into()), Some("fa")).await });
        tokio::task::yield_now().await;
        cache.retain_keys(|(sid, _)| sid != "p2");
        assert!(matches!(
            revoked_waiter.await.unwrap(),
            Err(ReserveError::Revoked)
        ));
        a.complete("stale".into(), 8);
        drop(b);
        let fresh = cache
            .reserve(("p2".into(), "a".into()), Some("new-fp"))
            .await
            .ok()
            .unwrap();
        fresh.complete("fresh".into(), 8);
        assert!(matches!(
            cache.reserve(("p2".into(), "a".into()), Some("new-fp")).await,
            Err(ReserveError::Hit(ref v)) if v == "fresh"
        ));

        // 4. clear_completed 同样必须吊销在途占位并唤醒等待者。
        let pending = cache
            .reserve(("p3".into(), "k".into()), Some("fp-3"))
            .await
            .ok()
            .unwrap();
        let c3 = Arc::clone(&cache);
        let clear_waiter =
            tokio::spawn(async move { c3.reserve(("p3".into(), "k".into()), Some("fp-3")).await });
        tokio::task::yield_now().await;
        cache.clear_completed();
        assert!(matches!(
            clear_waiter.await.unwrap(),
            Err(ReserveError::Revoked)
        ));
        pending.complete("stale-3".into(), 8);
        assert!(
            cache
                .reserve(("p3".into(), "k".into()), Some("fp-3"))
                .await
                .is_ok()
        );
    }
}
