//! 内置 MCP 通用防呆原语：短期幂等去重缓存、`client_request_id` 校验与防轮询提示。
//!
//! 供 `mesh_bg` 与 `mesh_team` 复用，防止模型重试重复派发任务。

use std::time::Duration;

use serde_json::Value;

use crate::idempotency::{
    ReserveError, SessionIdempotencyGuard, SessionIdempotencyPool, SessionPoolConfig,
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
/// 全局最多跟踪的活跃会话去重桶上限与总字节上限。
const MAX_TRACKED_SESSIONS: usize = 256;
const MAX_GLOBAL_BYTES: usize = 16 * 1024 * 1024;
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
pub struct IdempotencyGuard(SessionIdempotencyGuard<Value>);

impl IdempotencyGuard {
    /// 写入成功结果并唤醒同键并发等待者。
    pub fn complete(self, value: Value) {
        let payload = crate::util::json_serialized_len(&value);
        self.0.complete(value, payload);
    }
}

/// 按会话隔离的有界内存 LRU 幂等缓存，委托统一 [`SessionIdempotencyPool`]。
pub struct IdempotencyCache(SessionIdempotencyPool<Value>);

impl Default for IdempotencyCache {
    fn default() -> Self {
        Self(SessionIdempotencyPool::new(SessionPoolConfig {
            ttl: DEFAULT_IDEMPOTENCY_TTL,
            max_entries: DEFAULT_IDEMPOTENCY_MAX_ENTRIES,
            max_per_session_bytes: DEFAULT_IDEMPOTENCY_MAX_BYTES,
            max_inflight_per_session: MAX_INFLIGHT_RESERVATIONS,
            max_sessions: MAX_TRACKED_SESSIONS,
            max_global_bytes: MAX_GLOBAL_BYTES,
        }))
    }
}

impl IdempotencyCache {
    /// 原子占位：同键同指纹命中完成记录返回 `Deduplicated`、在途等待共享结果；异参返回冲突错误，会话吊销立即中止。
    pub async fn reserve(
        &self,
        session_id: &str,
        request_id: &str,
        fingerprint: &str,
    ) -> Result<ReserveOutcome, String> {
        let key_bytes = session_id.len() + request_id.len() + 32;
        match self
            .0
            .reserve(session_id, request_id, Some(fingerprint), key_bytes)
            .await
        {
            Ok(inner) => Ok(ReserveOutcome::Acquired(IdempotencyGuard(inner))),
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
        self.0.remove_session(session_id);
    }

    /// 清空全部缓存（服务停机时调用）。
    pub fn clear(&self) {
        self.0.clear();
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
