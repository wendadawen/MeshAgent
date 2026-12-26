//! 认证缓存与滑窗失败限流：双向 `link_id <-> token_hash` 索引与按来源隔离的限流桶。

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

/// 单来源 60 秒滑窗内允许的鉴权/配对码失败上限，按来源隔离防单个异常端连坐正常设备。
const AUTH_FAIL_WINDOW: Duration = Duration::from_secs(60);
pub(super) const AUTH_FAIL_LIMIT: usize = 24;
const AUTH_FAIL_MAX_BUCKETS: usize = 256;

/// 有效凭证哈希与 `link_id` 双向索引：按 `link_id` O(1) 精准移除单条，避免 `clear()` 连坐封锁正常设备。
#[derive(Default)]
pub(super) struct TokenHashIndex {
    pub(super) epoch: u64,
    by_hash: HashMap<String, String>,
    by_link: HashMap<String, String>,
}

impl TokenHashIndex {
    pub(super) fn contains_hash(&self, hash: &str) -> bool {
        self.by_hash.contains_key(hash)
    }

    pub(super) fn insert(&mut self, link_id: String, hash: String) {
        if let Some(old) = self.by_link.insert(link_id.clone(), hash.clone())
            && old != hash
        {
            self.by_hash.remove(&old);
        }
        self.by_hash.insert(hash, link_id);
    }

    pub(super) fn remove_by_link(&mut self, link_id: &str) {
        self.epoch = self.epoch.wrapping_add(1);
        if let Some(hash) = self.by_link.remove(link_id) {
            self.by_hash.remove(&hash);
        }
    }

    pub(super) fn remove_by_hash(&mut self, hash: &str) {
        if let Some(link_id) = self.by_hash.remove(hash) {
            self.by_link.remove(&link_id);
        }
    }
}

struct FailureBucket {
    failures: VecDeque<Instant>,
    last_seen_seq: u64,
}

impl FailureBucket {
    fn new(seq: u64) -> Self {
        Self {
            failures: VecDeque::new(),
            last_seen_seq: seq,
        }
    }
}

/// 按来源 IP / 中继归一桶维护 60 秒滑窗失败计数，驱逐低频试探桶保护活跃攻击限流。
#[derive(Default)]
pub(super) struct FailureLimiter {
    buckets: HashMap<String, FailureBucket>,
    seq: u64,
}

impl FailureLimiter {
    pub(super) fn is_limited(&mut self, bucket: &str) -> bool {
        let now = Instant::now();
        self.prune(now);
        self.buckets
            .get(bucket)
            .is_some_and(|entry| entry.failures.len() >= AUTH_FAIL_LIMIT)
    }

    pub(super) fn record(&mut self, bucket: &str) {
        let now = Instant::now();
        self.prune(now);
        if !self.buckets.contains_key(bucket) && self.buckets.len() >= AUTH_FAIL_MAX_BUCKETS {
            // 优先驱逐未达限流阈值的低频试探桶；全满时按最近活跃序号驱逐最久静默桶，
            // 防止满桶冻结尾戳或同微秒并列导致活跃暴力攻击者被反向优先释放。
            let victim = self
                .buckets
                .iter()
                .min_by_key(|(_, entry)| {
                    (
                        entry.failures.len() >= AUTH_FAIL_LIMIT,
                        entry.failures.len(),
                        entry.last_seen_seq,
                    )
                })
                .map(|(k, _)| k.clone());
            if let Some(key) = victim {
                self.buckets.remove(&key);
            }
        }
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        let entry = self
            .buckets
            .entry(bucket.to_owned())
            .or_insert_with(|| FailureBucket::new(seq));
        entry.last_seen_seq = seq;
        if entry.failures.len() < AUTH_FAIL_LIMIT {
            entry.failures.push_back(now);
        }
    }

    fn prune(&mut self, now: Instant) {
        self.buckets.retain(|_, entry| {
            while entry
                .failures
                .front()
                .is_some_and(|ts| now.duration_since(*ts) >= AUTH_FAIL_WINDOW)
            {
                entry.failures.pop_front();
            }
            !entry.failures.is_empty()
        });
    }
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

pub(super) fn rate_limit_bucket(peer: &str) -> String {
    let trimmed = peer.trim();
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return canonical_ip(sock.ip()).to_string();
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return canonical_ip(ip).to_string();
    }
    // 中继每次建连都会分配新的 `relay:<uuid>`，必须归一到固定中继桶防止无限换桶绕过限流。
    if trimmed.starts_with("relay:") {
        return "relay".to_owned();
    }
    if trimmed.is_empty() {
        "unknown".to_owned()
    } else {
        trimmed.to_owned()
    }
}
