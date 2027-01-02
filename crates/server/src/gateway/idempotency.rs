//! 网关写指令脱钩执行与幂等占位：直接使用 `crate::idempotency::IdempotencyCache`。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ErrorCode, ErrorPayload, Reply};

use crate::gateway::AppState;
use crate::idempotency::{IdempotencyCache, IdempotencyConfig, ReserveError};

const MAX_COMPLETED: usize = 256;
/// 撤回排队的回包带着原图，必须记得住，否则断线补发时这条消息就丢了。
const MAX_SINGLE_ENTRY_BYTES: usize =
    crate::sessions::MAX_MESSAGE_IMAGES_BASE64_BYTES + 2 * 1024 * 1024;
const MAX_COMPLETED_BYTES: usize = 2 * MAX_SINGLE_ENTRY_BYTES;
const MAX_INFLIGHT: usize = 256;
const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;
const TTL: Duration = Duration::from_secs(300);

pub(super) fn new_gateway_idempotency_cache() -> IdempotencyCache<String, Reply> {
    IdempotencyCache::new(IdempotencyConfig {
        ttl: TTL,
        max_entries: MAX_COMPLETED,
        max_bytes: MAX_COMPLETED_BYTES,
        max_single_entry_bytes: MAX_SINGLE_ENTRY_BYTES,
        max_inflight: MAX_INFLIGHT,
        reject_on_overload: false,
    })
}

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
    let guard = match key {
        Some(k) => match state.idempotency.reserve(k, Some(&fingerprint)).await {
            Ok(guard) => Some(guard),
            Err(ReserveError::Hit(cached)) => return Ok(cached),
            Err(ReserveError::Conflict) => {
                return Err(ErrorPayload::new(
                    ErrorCode::InvalidInput,
                    "幂等键已被不同参数的请求占用",
                ));
            }
            Err(ReserveError::Revoked) => {
                return Err(ErrorPayload::new(
                    ErrorCode::Storage,
                    "幂等占位已失效，请稍后重试",
                ));
            }
            // `reject_on_overload` 为 false，超载仅做防御性无缓存直通，绝不原地死循环。
            Err(ReserveError::Overloaded) => None,
        },
        None => None,
    };
    run_detached(state, |detached| {
        let fut = make_fut(detached);
        async move {
            let result = fut.await;
            if let (Ok(reply), Some(guard)) = (&result, guard) {
                let bytes = crate::util::json_serialized_len(reply);
                guard.complete(reply.clone(), bytes);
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
        let (link, token) = state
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
        assert_eq!(state.store.list_sessions(false).await.unwrap().len(), 1);

        // 2. SendMessage 断连取消后后台完成写入、封存幂等并跑完回合，重放不产生重复消息。
        let mut events = state.sessions.subscribe();
        let mk_send = || Command::SendMessage {
            turn_id: None,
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

        // 3. 断连后后台仍完成核销。只有确认保存的 Link 才进入列表并触发广播。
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
        crate::gateway::tests::within(state.detached_tasks.wait_empty()).await;
        let pending = state.auth.list_links().await.unwrap();
        assert_eq!(pending.len(), 2);
        assert!(pending.iter().all(|link| link.last_seen_at == 0));
        crate::gateway::stream_handshake::confirm_saved(
            &state,
            "local",
            mesh_protocol::ClientFrame::PairingSaved {
                token,
                previous_token: None,
            },
        )
        .await;
        let visible =
            crate::gateway::tests::dispatch_as(&state, Some(&principal), Command::ListLinks).await;
        let RpcResult::Ok(reply) = visible else {
            panic!("读取设备失败")
        };
        let Reply::Links { links } = *reply else {
            panic!("应返回设备列表")
        };
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].id, principal.link_id);
        wait_event(&mut events, |e| {
            matches!(
                e.event,
                Event::HubInvalidated {
                    scope: HubScope::Links
                }
            )
        })
        .await;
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
        let cache = Arc::new(new_gateway_idempotency_cache());
        let first = cache
            .reserve("send:l1:s1:k1".into(), Some("fp"))
            .await
            .expect("首次占位应成功");
        let c2 = Arc::clone(&cache);
        let mut waiter = std::pin::pin!(c2.reserve("send:l1:s1:k1".into(), Some("fp")));
        assert!(futures_util::poll!(&mut waiter).is_pending());
        cache.retain_keys(|_| false);
        let outcome = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("吊销占位后必须立即唤醒，不可死循环");
        assert!(matches!(outcome, Err(ReserveError::Revoked)));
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
