//! 网关写指令脱钩执行与幂等占位：薄包装 `crate::idempotency::IdempotencyCache`。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ErrorCode, ErrorPayload, Reply};

use crate::gateway::AppState;
use crate::idempotency::{
    IdempotencyCache as CoreCache, IdempotencyConfig, IdempotencyGuard as CoreGuard, ReserveError,
};

const MAX_COMPLETED: usize = 256;
const MAX_COMPLETED_BYTES: usize = 4 * 1024 * 1024;
const MAX_SINGLE_ENTRY_BYTES: usize = 512 * 1024;
const MAX_INFLIGHT: usize = 256;
const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;
const TTL: Duration = Duration::from_secs(300);

pub(super) async fn join_detached(
    handle: tokio::task::JoinHandle<Result<Reply, ErrorPayload>>,
) -> Result<Reply, ErrorPayload> {
    handle.await.unwrap_or_else(|err| {
        tracing::error!("后台写任务异常中断: {err}");
        Err(ErrorPayload::new(ErrorCode::Storage, "内部任务异常中断"))
    })
}

/// 将服务端写操作脱离连接取消边界执行，并登记停机跟踪，确保落盘、回滚与广播完整收敛。
pub(super) async fn run_detached<F, Fut>(
    state: &Arc<AppState>,
    make_fut: F,
) -> Result<Reply, ErrorPayload>
where
    F: FnOnce(Arc<AppState>) -> Fut,
    Fut: std::future::Future<Output = Result<Reply, ErrorPayload>> + Send + 'static,
{
    let permit = state.detached_tasks.track();
    let fut = make_fut(Arc::clone(state));
    join_detached(tokio::spawn(async move {
        let _permit = permit;
        fut.await
    }))
    .await
}

/// 先原子占位幂等键与参数指纹，再将占位句柄移入独立任务执行；断连只放弃等回包，服务端完成后自动封存结果。
pub(super) async fn run_detached_idempotent<F, Fut>(
    state: &Arc<AppState>,
    key: Option<String>,
    fingerprint: String,
    make_fut: F,
) -> Result<Reply, ErrorPayload>
where
    F: FnOnce(Arc<AppState>) -> Fut,
    Fut: std::future::Future<Output = Result<Reply, ErrorPayload>> + Send + 'static,
{
    let reservation = match state.idempotency.reserve(key, fingerprint).await {
        Ok(guard) => guard,
        Err(ReserveOutcome::Hit(cached)) => return Ok(*cached),
        Err(ReserveOutcome::Conflict) => {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "幂等键已被不同参数的请求占用",
            ));
        }
        Err(ReserveOutcome::Revoked) => {
            return Err(ErrorPayload::new(
                ErrorCode::Storage,
                "幂等占位已失效，请稍后重试",
            ));
        }
    };
    run_detached(state, |detached| {
        let fut = make_fut(detached);
        async move {
            let result = fut.await;
            if let Ok(reply) = &result {
                reservation.complete(reply);
            }
            result
        }
    })
    .await
}

pub(super) fn idem_key(raw: Option<&str>, prefix: &str) -> Result<Option<String>, ErrorPayload> {
    let Some(raw_str) = raw else {
        return Ok(None);
    };
    if raw_str.len() > MAX_IDEMPOTENCY_KEY_LEN {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            format!("幂等键长度超过 {MAX_IDEMPOTENCY_KEY_LEN} 字节上限"),
        ));
    }
    if crate::gateway::auth::has_forbidden_name_char(raw_str) {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "幂等键不能包含控制字符、零宽字符或双向文本控制符",
        ));
    }
    let trimmed = raw_str.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!("{prefix}:{trimmed}")))
}

pub(super) fn idem_fingerprint<T: serde::Serialize>(value: &T) -> Result<String, ErrorPayload> {
    let bytes = serde_json::to_vec(value).map_err(|err| {
        tracing::warn!("幂等指纹序列化失败: {err}");
        ErrorPayload::new(ErrorCode::InvalidInput, "请求参数序列化失败")
    })?;
    Ok(crate::util::sha256_hex(&bytes))
}

pub(super) enum ReserveOutcome {
    Hit(Box<Reply>),
    Conflict,
    Revoked,
}

pub(crate) struct IdempotencyCache {
    inner: CoreCache<String, Reply>,
}

pub(super) struct Reservation {
    guard: Option<CoreGuard<String, Reply>>,
}

impl IdempotencyCache {
    pub(super) fn new() -> Self {
        Self {
            inner: CoreCache::new(IdempotencyConfig {
                ttl: TTL,
                max_entries: MAX_COMPLETED,
                max_bytes: MAX_COMPLETED_BYTES,
                max_single_entry_bytes: MAX_SINGLE_ENTRY_BYTES,
                max_inflight: MAX_INFLIGHT,
                reject_on_overload: false,
            }),
        }
    }

    pub(super) async fn reserve(
        self: &Arc<Self>,
        key: Option<String>,
        fingerprint: String,
    ) -> Result<Reservation, ReserveOutcome> {
        let Some(k) = key else {
            return Ok(Reservation { guard: None });
        };
        match self.inner.reserve(k, Some(&fingerprint)).await {
            Ok(guard) => Ok(Reservation { guard: Some(guard) }),
            Err(ReserveError::Hit(reply)) => Err(ReserveOutcome::Hit(Box::new(reply))),
            Err(ReserveError::Conflict) => Err(ReserveOutcome::Conflict),
            Err(ReserveError::Revoked) => Err(ReserveOutcome::Revoked),
            // `reject_on_overload` 为 false，超载仅做防御性无缓存直通，绝不原地死循环。
            Err(ReserveError::Overloaded) => Ok(Reservation { guard: None }),
        }
    }
}

impl Reservation {
    pub(super) fn complete(self, reply: &Reply) {
        let Some(guard) = self.guard else { return };
        let bytes = crate::util::json_serialized_len(reply);
        guard.complete(reply.clone(), bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn wait_event(
        events: &mut tokio::sync::broadcast::Receiver<mesh_protocol::EventEnvelope>,
        mut pred: impl FnMut(&mesh_protocol::EventEnvelope) -> bool,
    ) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(env) = events.recv().await
                    && pred(&env)
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn detached_writes_and_idempotency_converge_after_caller_cancellation() {
        use crate::gateway::auth::Principal;
        use crate::gateway::router::dispatch;
        use crate::gateway::tests::test_app_state;
        use mesh_protocol::{
            Command, Event, HubScope, ModelSelection, PermissionMode, ProviderKind, RpcResult,
        };

        let (_dir, state) = test_app_state().await.unwrap();
        let lan = ["127.0.0.1:39771".to_owned()];
        let (code, _) = state
            .auth
            .create_pairing_code("Hub", &lan, None)
            .await
            .unwrap();
        let (link, _) = state
            .auth
            .redeem_pairing_code("local", &code, "测试端")
            .await
            .unwrap();
        let principal = Principal { link_id: link.id };

        // 1. CreateSession 断连取消后后台完成建会话并封存幂等结果，重放不重复创建。
        let mk_create = || Command::CreateSession {
            provider: ProviderKind::Mock,
            selection: ModelSelection {
                model: Some("mock-fast".into()),
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
            },
            cwd: None,
            title: Some("断连建会话".into()),
            permission: Some(PermissionMode::Auto),
            idempotency_key: Some("idem-create-1".into()),
        };
        {
            let mut fut = std::pin::pin!(dispatch(
                &state,
                uuid::Uuid::nil(),
                Some(&principal),
                "local",
                mk_create()
            ));
            assert!(futures_util::poll!(&mut fut).is_pending());
        }
        let RpcResult::Ok(reply) = dispatch(
            &state,
            uuid::Uuid::nil(),
            Some(&principal),
            "local",
            mk_create(),
        )
        .await
        else {
            panic!("重放 CreateSession 应命中幂等成功结果");
        };
        let Reply::Session(session) = *reply else {
            panic!("预期 Reply::Session");
        };
        assert_eq!(
            state.store.list_sessions(false, None).await.unwrap().len(),
            1
        );

        // 2. SendMessage 断连取消后后台完成写入、封存幂等并跑完回合，重放不产生重复消息。
        let mut events = state.sessions.subscribe();
        let mk_send = || Command::SendMessage {
            session_id: session.id.clone(),
            text: "你好".into(),
            images: Vec::new(),
            steer: false,
            idempotency_key: Some("idem-send-1".into()),
        };
        {
            let mut fut = std::pin::pin!(dispatch(
                &state,
                uuid::Uuid::nil(),
                Some(&principal),
                "local",
                mk_send()
            ));
            assert!(futures_util::poll!(&mut fut).is_pending());
        }
        let retry = dispatch(
            &state,
            uuid::Uuid::nil(),
            Some(&principal),
            "local",
            mk_send(),
        )
        .await;
        assert!(
            matches!(retry, RpcResult::Ok(ref r) if matches!(r.as_ref(), Reply::MessageAccepted { queued: false, .. }))
        );
        wait_event(&mut events, |e| {
            e.session_id.as_deref() == Some(session.id.as_str())
                && matches!(e.event, Event::TurnFinished { .. })
        })
        .await;
        let reloaded = state.sessions.get_session(&session.id).await.unwrap();
        assert_eq!(reloaded.status, mesh_protocol::SessionStatus::Idle);
        let history = state
            .store
            .list_session_events_before(&session.id, None, 20)
            .await
            .unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|e| matches!(e.event, Event::UserMessage { .. }))
                .count(),
            1
        );

        // 3. RedeemPairingCode 断连取消后后台仍持久化新 Link 并广播更新。
        let (code2, _) = state
            .auth
            .create_pairing_code("Hub", &lan, None)
            .await
            .unwrap();
        {
            let mut fut = std::pin::pin!(dispatch(
                &state,
                uuid::Uuid::nil(),
                None,
                "local",
                Command::RedeemPairingCode {
                    code: code2,
                    link_name: "断连端".into(),
                }
            ));
            assert!(futures_util::poll!(&mut fut).is_pending());
        }
        wait_event(&mut events, |e| {
            matches!(
                e.event,
                Event::HubInvalidated {
                    scope: HubScope::Links
                }
            )
        })
        .await;
        assert_eq!(state.auth.list_links().await.unwrap().len(), 2);
    }

    #[test]
    fn idem_key_rejects_oversized_key() {
        assert_eq!(idem_key(None, "p"), Ok(None));
        assert_eq!(idem_key(Some("   "), "p"), Ok(None));
        assert_eq!(
            idem_key(Some(&"k".repeat(MAX_IDEMPOTENCY_KEY_LEN)), "p"),
            Ok(Some(format!("p:{}", "k".repeat(MAX_IDEMPOTENCY_KEY_LEN))))
        );
        let err = idem_key(Some(&"k".repeat(MAX_IDEMPOTENCY_KEY_LEN + 1)), "p")
            .expect_err("超长幂等键必须返回错误");
        assert_eq!(err.code, ErrorCode::InvalidInput);
    }

    #[tokio::test]
    async fn reserve_exits_on_revoked_without_spinning() {
        let cache = Arc::new(IdempotencyCache::new());
        let first = cache
            .reserve(Some("send:l1:s1:k1".into()), "fp".into())
            .await
            .ok()
            .expect("首次占位应成功");
        let c2 = Arc::clone(&cache);
        let mut waiter = std::pin::pin!(c2.reserve(Some("send:l1:s1:k1".into()), "fp".into()));
        assert!(futures_util::poll!(&mut waiter).is_pending());
        cache.inner.retain_keys(|_| false);
        let outcome = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("吊销占位后必须立即唤醒，不可死循环");
        assert!(matches!(outcome, Err(ReserveOutcome::Revoked)));
        drop(first);
    }

    #[test]
    fn idem_fingerprint_rejects_serialization_failure_instead_of_empty_hash() {
        struct FailSerialize;
        impl serde::Serialize for FailSerialize {
            fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("serialize failed"))
            }
        }
        let err = idem_fingerprint(&FailSerialize).expect_err("序列化失败必须显式报错");
        assert_eq!(err.code, ErrorCode::InvalidInput);
        let ok = idem_fingerprint(&("send", "s1")).expect("正常参数应成功生成指纹");
        assert_ne!(ok, crate::util::sha256_hex(b""));
        assert_eq!(ok.len(), 64);
    }
}
