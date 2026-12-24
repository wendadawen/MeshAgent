//! 内置 MCP 通用防呆原语：UTF-8 字节边界截断与短期幂等去重缓存。
//!
//! 供 `mesh_bg` 与 `mesh_team` 复用，避免大段中文输出触发 CLI 落盘，并防止模型重试重复派发任务。

use std::time::Duration;

use serde_json::Value;

use crate::idempotency::{
    IdempotencyCache as CoreCache, IdempotencyConfig, IdempotencyGuard as CoreGuard, ReserveError,
};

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
    let prefix = crate::util::truncate_utf8(text, max_bytes);
    (prefix, prefix.len() < text.len())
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

pub(crate) fn mark_deduplicated(mut value: Value) -> Value {
    if let Some(obj) = value.as_object_mut() {
        obj.insert("deduplicated".to_owned(), Value::Bool(true));
    }
    value
}

type CacheKey = (String, String);

/// 幂等占位结果：首次取得执行权或命中同指纹去重缓存。
pub enum ReserveOutcome {
    Acquired(IdempotencyGuard),
    Deduplicated(Value),
}

/// 并发请求按键原子占位守卫：成功时调用 [`Self::complete`] 落盘并广播；失败或取消时 Drop 自动释放占位。
pub struct IdempotencyGuard {
    inner: CoreGuard<CacheKey, Value>,
    key_bytes: usize,
}

impl IdempotencyGuard {
    /// 写入成功结果并唤醒同键并发等待者。
    pub fn complete(self, value: Value) {
        let payload = serde_json::to_vec(&value).map(|v| v.len()).unwrap_or(0);
        self.inner.complete(value, self.key_bytes + payload);
    }
}

/// 有界内存 LRU 幂等缓存（按 `(session_id, tool, client_request_id)` 隔离）。
pub struct IdempotencyCache {
    inner: CoreCache<CacheKey, Value>,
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
    pub fn with_limits(ttl: Duration, max_entries: usize, max_bytes: usize) -> Self {
        Self {
            inner: CoreCache::new(IdempotencyConfig {
                ttl,
                max_entries,
                max_bytes,
                max_single_entry_bytes: max_bytes,
                max_inflight: MAX_INFLIGHT_RESERVATIONS,
                reject_on_overload: true,
            }),
        }
    }

    /// 原子占位：同键同指纹命中完成记录返回 `Deduplicated`、在途等待共享结果；异参返回冲突错误，会话吊销立即中止。
    pub async fn reserve(
        &self,
        session_id: &str,
        request_id: &str,
        fingerprint: &str,
    ) -> Result<ReserveOutcome, String> {
        let key_bytes = session_id.len() + request_id.len() + 32;
        let key = (session_id.to_owned(), request_id.to_owned());
        match self.inner.reserve(key, Some(fingerprint)).await {
            Ok(inner) => Ok(ReserveOutcome::Acquired(IdempotencyGuard {
                inner,
                key_bytes,
            })),
            Err(ReserveError::Hit(val)) => Ok(ReserveOutcome::Deduplicated(mark_deduplicated(val))),
            Err(ReserveError::Conflict) => Err(
                "client_request_id 已被用于不同参数的后台任务请求，请更换新的 client_request_id"
                    .into(),
            ),
            Err(ReserveError::Revoked) => Err("会话已归档或令牌已吊销，请求已中止".into()),
            Err(ReserveError::Overloaded) => Err("并发后台任务请求过多，请稍后重试".into()),
        }
    }

    /// 清理指定会话的已完成去重缓存并立即吊销在途等待占位（会话归档/令牌吊销时调用）。
    pub fn remove_session(&self, session_id: &str) {
        self.inner.retain_keys(|(sid, _)| sid != session_id);
    }

    /// 清空全部缓存（服务停机时调用）。
    pub fn clear(&self) {
        self.inner.clear_completed();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use serde_json::json;

    #[test]
    fn utf8_truncation_and_request_id_validation() {
        let sample = "你好世界🚀测试";
        let (prefix, cut) = truncate_utf8_prefix(sample, 10);
        assert!(cut);
        assert_eq!(prefix, "你好世");
        assert_eq!(truncate_utf8_prefix(sample, 22), (sample, false));

        assert_eq!(truncate_utf8_tail(sample, 8), ("测试", true));
        assert_eq!(truncate_utf8_tail(sample, 10), ("🚀测试", true));
        assert_eq!(truncate_utf8_tail(sample, 100), (sample, false));

        let too_long = "a".repeat(MAX_CLIENT_REQUEST_ID_BYTES + 1);
        assert!(validate_request_id(Some(&too_long)).is_err());
        assert_eq!(validate_request_id(Some("  req-1  ")), Ok(Some("req-1")));
        assert_eq!(validate_request_id(Some("   ")), Ok(None));
    }

    #[tokio::test]
    async fn reserve_enforces_fingerprint_conflict_revocation_and_session_isolation() {
        let cache = Arc::new(IdempotencyCache::default());
        let g = match cache.reserve("s1", "r1", "fp-run-a").await.unwrap() {
            ReserveOutcome::Acquired(g) => g,
            ReserveOutcome::Deduplicated(_) => panic!("首次占位应获得守卫"),
        };
        g.complete(json!({ "id": "bg-1" }));
        match cache.reserve("s1", "r1", "fp-run-a").await.unwrap() {
            ReserveOutcome::Deduplicated(v) => {
                assert_eq!(v, json!({ "id": "bg-1", "deduplicated": true }));
            }
            ReserveOutcome::Acquired(_) => panic!("同参重试应命中去重缓存"),
        }
        assert!(cache.reserve("s1", "r1", "fp-run-b").await.is_err());
        assert!(matches!(
            cache.reserve("s2", "r1", "fp-run-b").await,
            Ok(ReserveOutcome::Acquired(_))
        ));

        let hold = match cache.reserve("s1", "r2", "fp-hold").await.unwrap() {
            ReserveOutcome::Acquired(g) => g,
            ReserveOutcome::Deduplicated(_) => panic!("应获得在途守卫"),
        };
        let c2 = Arc::clone(&cache);
        let waiter = tokio::spawn(async move { c2.reserve("s1", "r2", "fp-hold").await });
        tokio::task::yield_now().await;
        cache.remove_session("s1");
        let err = waiter
            .await
            .unwrap()
            .err()
            .expect("吊销会话应立即中止等待者");
        assert!(err.contains("吊销") || err.contains("归档"));
        drop(hold);
        assert!(matches!(
            cache.reserve("s1", "r1", "fp-run-a").await,
            Ok(ReserveOutcome::Acquired(_))
        ));
    }
}
