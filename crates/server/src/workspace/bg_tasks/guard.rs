//! 内置 MCP 通用防呆原语：UTF-8 字节边界截断与短期幂等去重缓存。
//!
//! 供 `mesh_bg` 与 `mesh_team` 复用，避免大段中文输出触发 CLI 落盘，并防止模型重试重复派发任务。

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

/// 内置 MCP 单次文本输出默认 UTF-8 字节上限（24 KiB）。
pub const DEFAULT_MCP_OUTPUT_MAX_BYTES: usize = 24 * 1024;
/// 异步写工具幂等去重默认保留窗口（5 分钟）。
pub const DEFAULT_IDEMPOTENCY_TTL: Duration = Duration::from_secs(5 * 60);
/// 幂等去重 LRU 缓存默认条目上限。
pub const DEFAULT_IDEMPOTENCY_MAX_ENTRIES: usize = 128;
/// 异步派发/调度类工具返回 JSON 中附带的防轮询指令。
pub const ASYNC_WAKE_NEXT_HINT: &str = "Completion wakes this session automatically. Do not poll or sleep; continue other work or end your turn now.";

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
    expires_at: Instant,
}

/// 有界内存 LRU 幂等缓存（按 `(session_id, tool, client_request_id)` 隔离）。
pub struct IdempotencyCache {
    ttl: Duration,
    max_entries: usize,
    entries: Mutex<VecDeque<CacheEntry>>,
}

impl Default for IdempotencyCache {
    fn default() -> Self {
        Self::new(DEFAULT_IDEMPOTENCY_TTL, DEFAULT_IDEMPOTENCY_MAX_ENTRIES)
    }
}

impl IdempotencyCache {
    pub fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl,
            max_entries: max_entries.max(1),
            entries: Mutex::new(VecDeque::new()),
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

    fn get_at(
        &self,
        session_id: &str,
        tool: &str,
        request_id: &str,
        now: Instant,
    ) -> Option<Value> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|entry| entry.expires_at > now);
        let pos = entries.iter().position(|entry| {
            entry.key.0 == session_id && entry.key.1 == tool && entry.key.2 == request_id
        })?;
        let entry = entries.remove(pos)?;
        let mut out = entry.value.clone();
        if let Some(obj) = out.as_object_mut() {
            obj.insert("deduplicated".to_owned(), Value::Bool(true));
        }
        entries.push_back(entry);
        Some(out)
    }

    fn insert_at(
        &self,
        session_id: &str,
        tool: &str,
        request_id: &str,
        value: Value,
        now: Instant,
    ) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|entry| entry.expires_at > now);
        entries.retain(|entry| {
            !(entry.key.0 == session_id && entry.key.1 == tool && entry.key.2 == request_id)
        });
        while entries.len() >= self.max_entries {
            entries.pop_front();
        }
        entries.push_back(CacheEntry {
            key: (
                session_id.to_owned(),
                tool.to_owned(),
                request_id.to_owned(),
            ),
            value,
            expires_at: now + self.ttl,
        });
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
}
