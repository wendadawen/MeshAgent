//! 内置 MCP 通用防呆原语：短期幂等去重缓存、`client_request_id` 校验与防轮询提示。
//!
//! 供 `mesh_bg` 与 `mesh_team` 复用，防止模型重试重复派发任务。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::idempotency::{
    IdempotencyCache as CoreCache, IdempotencyConfig, IdempotencyGuard as CoreGuard, ReserveError,
};

/// 内置 MCP 单次文本输出默认 UTF-8 字节上限（24 KiB）。
pub const DEFAULT_MCP_OUTPUT_MAX_BYTES: usize = 24 * 1024;
/// 异步写工具幂等去重默认保留窗口（5 分钟）。
pub const DEFAULT_IDEMPOTENCY_TTL: Duration = Duration::from_secs(5 * 60);
/// 单个会话幂等去重 LRU 缓存默认条目上限（按会话隔离，互不驱逐）。
pub const DEFAULT_IDEMPOTENCY_MAX_ENTRIES: usize = 128;
/// 单个会话幂等去重缓存默认总字节上限（2 MiB）。
pub const DEFAULT_IDEMPOTENCY_MAX_BYTES: usize = 2 * 1024 * 1024;
/// 幂等键 `client_request_id` 最大字节长度。
const MAX_CLIENT_REQUEST_ID_BYTES: usize = 128;
/// 并发在途占位上限，防止异常重试堆积内存。
const MAX_INFLIGHT_RESERVATIONS: usize = 128;
/// 异步派发/调度类工具返回 JSON 中附带的防轮询指令。
const ASYNC_WAKE_NEXT_HINT: &str = "Completion wakes this session automatically. Do not poll or sleep; continue other work or end your turn now.";

fn is_forbidden_req_id_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

/// 校验并提取可选的 `client_request_id`，拒绝超长、控制字符与 Unicode BiDi 混淆符。
pub fn validate_request_id(raw: Option<&str>) -> Result<Option<&str>, String> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.len() > MAX_CLIENT_REQUEST_ID_BYTES {
        return Err(format!(
            "client_request_id 长度超出上限（最大 {MAX_CLIENT_REQUEST_ID_BYTES} 字节）"
        ));
    }
    if trimmed.chars().any(is_forbidden_req_id_char) {
        return Err("client_request_id 不能包含控制字符或双向文本控制符".into());
    }
    Ok(Some(trimmed))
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

/// 幂等占位结果：首次取得执行权或命中同指纹去重缓存。
pub enum ReserveOutcome {
    Acquired(IdempotencyGuard),
    Deduplicated(Value),
}

/// 并发请求按键原子占位守卫：成功时调用 [`Self::complete`] 落盘并广播；失败或取消时 Drop 自动释放占位。
pub struct IdempotencyGuard {
    inner: CoreGuard<String, Value>,
    key_bytes: usize,
}

impl IdempotencyGuard {
    /// 写入成功结果并唤醒同键并发等待者。
    pub fn complete(self, value: Value) {
        let payload = serde_json::to_vec(&value).map(|v| v.len()).unwrap_or(0);
        self.inner.complete(value, self.key_bytes + payload);
    }
}

/// 按会话隔离的有界内存 LRU 幂等缓存，避免单一噪音会话挤占驱逐其他会话有效幂等键。
pub struct IdempotencyCache {
    per_session: Mutex<HashMap<String, Arc<CoreCache<String, Value>>>>,
    ttl: Duration,
    max_entries: usize,
    max_bytes: usize,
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
    fn with_limits(ttl: Duration, max_entries: usize, max_bytes: usize) -> Self {
        Self {
            per_session: Mutex::new(HashMap::new()),
            ttl,
            max_entries,
            max_bytes,
        }
    }

    fn session_cache(&self, session_id: &str) -> Arc<CoreCache<String, Value>> {
        let mut map = crate::util::lock_unpoisoned(&self.per_session);
        Arc::clone(map.entry(session_id.to_owned()).or_insert_with(|| {
            Arc::new(CoreCache::new(IdempotencyConfig {
                ttl: self.ttl,
                max_entries: self.max_entries,
                max_bytes: self.max_bytes,
                max_single_entry_bytes: self.max_bytes,
                max_inflight: MAX_INFLIGHT_RESERVATIONS,
                reject_on_overload: true,
            }))
        }))
    }

    /// 原子占位：同键同指纹命中完成记录返回 `Deduplicated`、在途等待共享结果；异参返回冲突错误，会话吊销立即中止。
    pub async fn reserve(
        &self,
        session_id: &str,
        request_id: &str,
        fingerprint: &str,
    ) -> Result<ReserveOutcome, String> {
        let key_bytes = session_id.len() + request_id.len() + 32;
        let cache = self.session_cache(session_id);
        match cache
            .reserve(request_id.to_owned(), Some(fingerprint))
            .await
        {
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
        let removed = crate::util::lock_unpoisoned(&self.per_session).remove(session_id);
        if let Some(cache) = removed {
            cache.retain_keys(|_| false);
        }
    }

    /// 清空全部缓存（服务停机时调用）。
    pub fn clear(&self) {
        let all: Vec<_> = crate::util::lock_unpoisoned(&self.per_session)
            .drain()
            .map(|(_, c)| c)
            .collect();
        for cache in all {
            cache.clear_completed();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use serde_json::json;

    #[test]
    fn request_id_validation() {
        let too_long = "a".repeat(MAX_CLIENT_REQUEST_ID_BYTES + 1);
        assert!(validate_request_id(Some(&too_long)).is_err());
        assert_eq!(validate_request_id(Some("  req-1  ")), Ok(Some("req-1")));
        assert_eq!(validate_request_id(Some("   ")), Ok(None));
        assert!(validate_request_id(Some("a\nb")).is_err());
        assert!(validate_request_id(Some("a\0b")).is_err());
        assert!(validate_request_id(Some("a\u{202E}b")).is_err());
    }

    #[tokio::test]
    async fn noisy_session_cannot_evict_other_session_idempotency_keys() {
        let cache = IdempotencyCache::default();
        let g = match cache.reserve("victim", "keep-me", "fp-1").await.unwrap() {
            ReserveOutcome::Acquired(g) => g,
            ReserveOutcome::Deduplicated(_) => panic!("首次占位应成功"),
        };
        g.complete(json!({ "id": "tmr-1" }));
        for i in 0..DEFAULT_IDEMPOTENCY_MAX_ENTRIES + 16 {
            let key = format!("noise-{i}");
            if let ReserveOutcome::Acquired(ng) =
                cache.reserve("noisy", &key, "fp-n").await.unwrap()
            {
                ng.complete(json!({ "i": i }));
            }
        }
        assert!(matches!(
            cache.reserve("victim", "keep-me", "fp-1").await.unwrap(),
            ReserveOutcome::Deduplicated(_)
        ));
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
