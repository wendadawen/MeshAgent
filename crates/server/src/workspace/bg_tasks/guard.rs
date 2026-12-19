//! 内置 MCP 通用防呆原语：UTF-8 字节边界截断与短期幂等去重缓存。
//!
//! 供 `mesh_bg` 与 `mesh_team` 复用，避免大段中文输出触发 CLI 落盘，并防止模型重试重复派发任务。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::watch;

/// 内置 MCP 单次文本输出默认 UTF-8 字节上限（24 KiB）。
pub const DEFAULT_MCP_OUTPUT_MAX_BYTES: usize = 24 * 1024;
/// 异步写工具幂等去重默认保留窗口（5 分钟）。
pub const DEFAULT_IDEMPOTENCY_TTL: Duration = Duration::from_secs(5 * 60);
/// 幂等去重 LRU 缓存默认条目上限。
pub const DEFAULT_IDEMPOTENCY_MAX_ENTRIES: usize = 128;
/// 幂等去重缓存默认总字节上限（2 MiB）。
pub const DEFAULT_IDEMPOTENCY_MAX_BYTES: usize = 2 * 1024 * 1024;
/// 幂等键 `client_request_id` 最大字节长度。
pub const MAX_CLIENT_REQUEST_ID_BYTES: usize = 128;
/// 并发在途占位上限，防止异常重试堆积内存。
const MAX_INFLIGHT_RESERVATIONS: usize = 128;
/// 异步派发/调度类工具返回 JSON 中附带的防轮询指令。
pub const ASYNC_WAKE_NEXT_HINT: &str = "Completion wakes this session automatically. Do not poll or sleep; continue other work or end your turn now.";

/// 校验并提取可选的 `client_request_id`，超长直接拒绝以防内存放大。
pub fn validate_request_id(raw: Option<&str>) -> Result<Option<&str>, String> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.len() > MAX_CLIENT_REQUEST_ID_BYTES {
        return Err(format!(
            "client_request_id 长度超出上限（最大 {MAX_CLIENT_REQUEST_ID_BYTES} 字节）"
        ));
    }
    Ok(Some(trimmed))
}

/// 按完整 UTF-8 字符边界截取前缀，返回 `(子串, 是否发生截断)`。
pub fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

/// 按完整 UTF-8 字符边界截取末尾，返回 `(子串, 是否发生截断)`。
pub fn truncate_utf8_tail(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    (&text[start..], true)
}

/// 在 JSON 对象上附加 `next` 防轮询指令。
pub fn with_next_hint(mut value: Value) -> Value {
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "next".to_owned(),
            Value::String(ASYNC_WAKE_NEXT_HINT.to_owned()),
        );
    }
    value
}

type CacheKey = (String, String, String);

struct CacheEntry {
    key: CacheKey,
    value: Value,
    bytes: usize,
    expires_at: Instant,
}

#[derive(Default)]
struct CacheState {
    entries: VecDeque<CacheEntry>,
    total_bytes: usize,
    in_flight: HashMap<CacheKey, watch::Sender<Option<Value>>>,
}

impl CacheState {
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

    fn get_completed(&mut self, key: &CacheKey, now: Instant) -> Option<Value> {
        self.purge_expired(now);
        let pos = self.entries.iter().position(|entry| entry.key == *key)?;
        let entry = self.entries.remove(pos)?;
        let out = mark_deduplicated(entry.value.clone());
        self.entries.push_back(entry);
        Some(out)
    }

    fn insert_completed(
        &mut self,
        key: CacheKey,
        value: Value,
        ttl: Duration,
        max_entries: usize,
        max_bytes: usize,
        now: Instant,
    ) {
        self.purge_expired(now);
        let entry_bytes = estimate_entry_bytes(&key, &value);
        if entry_bytes > max_bytes {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|e| e.key == key)
            && let Some(old) = self.entries.remove(pos)
        {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        while self.entries.len() >= max_entries
            || self.total_bytes.saturating_add(entry_bytes) > max_bytes
        {
            let Some(evicted) = self.entries.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
        self.entries.push_back(CacheEntry {
            key,
            value,
            bytes: entry_bytes,
            expires_at: now + ttl,
        });
    }
}

fn estimate_entry_bytes(key: &CacheKey, value: &Value) -> usize {
    let payload = serde_json::to_vec(value).map(|v| v.len()).unwrap_or(0);
    key.0.len() + key.1.len() + key.2.len() + payload
}

fn mark_deduplicated(mut value: Value) -> Value {
    if let Some(obj) = value.as_object_mut() {
        obj.insert("deduplicated".to_owned(), Value::Bool(true));
    }
    value
}

/// 并发请求按键原子占位守卫：成功时调用 [`Self::complete`] 落盘并广播；失败或取消时 Drop 自动释放占位。
pub struct IdempotencyGuard {
    state: Arc<Mutex<CacheState>>,
    ttl: Duration,
    max_entries: usize,
    max_bytes: usize,
    key: Option<CacheKey>,
}

impl IdempotencyGuard {
    /// 写入成功结果并唤醒同键并发等待者。
    pub fn complete(mut self, value: Value) {
        let Some(key) = self.key.take() else { return };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let tx = st.in_flight.remove(&key);
        st.insert_completed(
            key,
            value.clone(),
            self.ttl,
            self.max_entries,
            self.max_bytes,
            Instant::now(),
        );
        if let Some(tx) = tx {
            let _ = tx.send(Some(value));
        }
    }
}

impl Drop for IdempotencyGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .in_flight
                .remove(&key);
        }
    }
}

/// 有界内存 LRU 幂等缓存（按 `(session_id, tool, client_request_id)` 隔离，兼顾条目数、总字节与并发占位）。
pub struct IdempotencyCache {
    ttl: Duration,
    max_entries: usize,
    max_bytes: usize,
    state: Arc<Mutex<CacheState>>,
}

impl Default for IdempotencyCache {
    fn default() -> Self {
        Self::with_limits(
            DEFAULT_IDEMPOTENCY_TTL,
            DEFAULT_IDEMPOTENCY_MAX_ENTRIES,
            DEFAULT_IDEMPOTENCY_MAX_BYTES,
        )
    }
}

impl IdempotencyCache {
    pub fn new(ttl: Duration, max_entries: usize) -> Self {
        Self::with_limits(ttl, max_entries, DEFAULT_IDEMPOTENCY_MAX_BYTES)
    }

    pub fn with_limits(ttl: Duration, max_entries: usize, max_bytes: usize) -> Self {
        Self {
            ttl,
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
            state: Arc::new(Mutex::new(CacheState::default())),
        }
    }

    /// 命中有效去重记录时刷新 LRU 顺序，并在对象副本上标记 `deduplicated: true`。
    pub fn get(&self, session_id: &str, tool: &str, request_id: &str) -> Option<Value> {
        self.get_at(session_id, tool, request_id, Instant::now())
    }

    /// 仅在工具执行成功后写入幂等记录；失败请求绝不缓存以便模型修正重试。
    pub fn insert(&self, session_id: &str, tool: &str, request_id: &str, value: Value) {
        self.insert_at(session_id, tool, request_id, value, Instant::now());
    }

    /// 原子占位：若已有完成记录返回 `Err(deduplicated)`；若同键正在执行则等待结果；否则获得执行守卫。
    pub async fn reserve(
        &self,
        session_id: &str,
        tool: &str,
        request_id: &str,
    ) -> Result<IdempotencyGuard, Value> {
        let key = (
            session_id.to_owned(),
            tool.to_owned(),
            request_id.to_owned(),
        );
        loop {
            let mut waiter = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(hit) = st.get_completed(&key, Instant::now()) {
                    return Err(hit);
                }
                if let Some(tx) = st.in_flight.get(&key) {
                    tx.subscribe()
                } else {
                    let guard_key = if st.in_flight.len() < MAX_INFLIGHT_RESERVATIONS {
                        let (tx, _) = watch::channel(None);
                        st.in_flight.insert(key.clone(), tx);
                        Some(key)
                    } else {
                        None
                    };
                    return Ok(IdempotencyGuard {
                        state: Arc::clone(&self.state),
                        ttl: self.ttl,
                        max_entries: self.max_entries,
                        max_bytes: self.max_bytes,
                        key: guard_key,
                    });
                }
            };
            if waiter.changed().await.is_ok()
                && let Some(val) = waiter.borrow().clone()
            {
                return Err(mark_deduplicated(val));
            }
        }
    }

    /// 清理指定会话的已完成去重缓存（会话归档/令牌吊销时调用）。
    pub fn remove_session(&self, session_id: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut retained_bytes = 0usize;
        st.entries.retain(|entry| {
            let keep = entry.key.0 != session_id;
            if keep {
                retained_bytes += entry.bytes;
            }
            keep
        });
        st.total_bytes = retained_bytes;
    }

    /// 清空全部缓存（服务停机时调用）。
    pub fn clear(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.entries.clear();
        st.total_bytes = 0;
    }

    fn get_at(
        &self,
        session_id: &str,
        tool: &str,
        request_id: &str,
        now: Instant,
    ) -> Option<Value> {
        let key = (
            session_id.to_owned(),
            tool.to_owned(),
            request_id.to_owned(),
        );
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_completed(&key, now)
    }

    fn insert_at(
        &self,
        session_id: &str,
        tool: &str,
        request_id: &str,
        value: Value,
        now: Instant,
    ) {
        let key = (
            session_id.to_owned(),
            tool.to_owned(),
            request_id.to_owned(),
        );
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert_completed(key, value, self.ttl, self.max_entries, self.max_bytes, now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn utf8_truncation_respects_char_boundaries() {
        let sample = "你好世界🚀测试";
        // "你" 3B, "好" 3B, "世" 3B, "界" 3B, "🚀" 4B, "测" 3B, "试" 3B = 22B
        let (prefix, cut) = truncate_utf8_prefix(sample, 10);
        assert!(cut);
        assert_eq!(prefix, "你好世");
        assert!(prefix.len() <= 10);

        let (prefix_full, cut_full) = truncate_utf8_prefix(sample, 22);
        assert!(!cut_full);
        assert_eq!(prefix_full, sample);

        let (tail, tail_cut) = truncate_utf8_tail(sample, 8);
        assert!(tail_cut);
        assert_eq!(tail, "测试");
        assert!(tail.len() <= 8);

        let (tail_emoji, emoji_cut) = truncate_utf8_tail(sample, 10);
        assert!(emoji_cut);
        assert_eq!(tail_emoji, "🚀测试");

        let (tail_full, tail_cut_full) = truncate_utf8_tail(sample, 100);
        assert!(!tail_cut_full);
        assert_eq!(tail_full, sample);
    }

    #[test]
    fn idempotency_cache_deduplicates_expires_and_evicts_lru() {
        let cache = IdempotencyCache::new(Duration::from_secs(300), 2);
        let t0 = Instant::now();
        cache.insert_at("s1", "run", "r1", json!({ "id": "t1" }), t0);
        cache.insert_at("s1", "run", "r2", json!({ "id": "t2" }), t0);

        // 命中 r1 使其变为最近使用，新增 r3 时应淘汰 r2 而非 r1。
        let hit = cache.get_at("s1", "run", "r1", t0 + Duration::from_secs(10));
        assert_eq!(hit, Some(json!({ "id": "t1", "deduplicated": true })));

        // 按会话与工具名严格隔离。
        assert!(cache.get_at("s2", "run", "r1", t0).is_none());
        assert!(cache.get_at("s1", "timer", "r1", t0).is_none());

        cache.insert_at(
            "s1",
            "run",
            "r3",
            json!({ "id": "t3" }),
            t0 + Duration::from_secs(20),
        );
        assert!(
            cache
                .get_at("s1", "run", "r2", t0 + Duration::from_secs(21))
                .is_none()
        );
        assert!(
            cache
                .get_at("s1", "run", "r1", t0 + Duration::from_secs(21))
                .is_some()
        );
        assert!(
            cache
                .get_at("s1", "run", "r3", t0 + Duration::from_secs(21))
                .is_some()
        );

        // 超过 TTL 后自动失效。
        assert!(
            cache
                .get_at("s1", "run", "r1", t0 + Duration::from_secs(301))
                .is_none()
        );
    }

    #[test]
    fn idempotency_cache_enforces_byte_limit_request_id_len_and_session_revoke() {
        let too_long = "a".repeat(MAX_CLIENT_REQUEST_ID_BYTES + 1);
        assert!(validate_request_id(Some(&too_long)).is_err());
        assert_eq!(validate_request_id(Some("  req-1  ")), Ok(Some("req-1")));
        assert_eq!(validate_request_id(Some("   ")), Ok(None));

        let cache = IdempotencyCache::with_limits(Duration::from_secs(300), 64, 80);
        let t0 = Instant::now();
        cache.insert_at(
            "s1",
            "run",
            "k1",
            json!({ "v": "12345678901234567890" }),
            t0,
        );
        cache.insert_at(
            "s1",
            "run",
            "k2",
            json!({ "v": "12345678901234567890" }),
            t0,
        );
        // 写入超额字节条目触发淘汰，并拒绝单条超过上限的值。
        cache.insert_at("s1", "run", "k3", json!({ "v": "x".repeat(200) }), t0);
        assert!(cache.get_at("s1", "run", "k3", t0).is_none());
        cache.insert_at(
            "s2",
            "run",
            "k4",
            json!({ "v": "12345678901234567890" }),
            t0,
        );
        assert!(cache.get_at("s1", "run", "k1", t0).is_none());
        cache.remove_session("s2");
        assert!(cache.get_at("s2", "run", "k4", t0).is_none());
    }

    #[tokio::test]
    async fn idempotency_reserve_deduplicates_concurrent_callers_and_releases_on_drop() {
        let cache = Arc::new(IdempotencyCache::default());
        let g1 = cache
            .reserve("s1", "run", "same-key")
            .await
            .expect("leader");
        let c2 = Arc::clone(&cache);
        let waiter = tokio::spawn(async move { c2.reserve("s1", "run", "same-key").await });
        tokio::task::yield_now().await;
        g1.complete(json!({ "id": "bg-1" }));
        let res = waiter.await.expect("join");
        assert_eq!(
            res.err(),
            Some(json!({ "id": "bg-1", "deduplicated": true }))
        );

        // 失败/未提交时 Drop 释放占位，等待者可重新获得执行权。
        let g_fail = cache
            .reserve("s1", "run", "retry-key")
            .await
            .expect("first");
        let c3 = Arc::clone(&cache);
        let waiter2 = tokio::spawn(async move { c3.reserve("s1", "run", "retry-key").await });
        tokio::task::yield_now().await;
        drop(g_fail);
        let g_retry = waiter2.await.expect("join").expect("acquired after drop");
        g_retry.complete(json!({ "id": "bg-2" }));
        assert_eq!(
            cache.get("s1", "run", "retry-key"),
            Some(json!({ "id": "bg-2", "deduplicated": true }))
        );
    }
}
