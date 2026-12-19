//! 幂等请求按键原子占位（带参数指纹校验与字节上限）。首个请求失败或取消时，Drop 同步释放占位，等待者重新竞争。
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mesh_protocol::{ErrorCode, ErrorPayload, Reply, RpcResult};
use tokio::sync::watch;

const MAX_COMPLETED: usize = 256;
const MAX_COMPLETED_BYTES: usize = 4 * 1024 * 1024;
const MAX_SINGLE_ENTRY_BYTES: usize = 512 * 1024;
const MAX_INFLIGHT: usize = 256;
const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;
const TTL: Duration = Duration::from_secs(300);

pub(super) async fn join_detached(handle: tokio::task::JoinHandle<RpcResult>) -> RpcResult {
    handle.await.unwrap_or_else(|err| {
        RpcResult::Err(ErrorPayload::new(ErrorCode::Storage, err.to_string()))
    })
}

/// 将服务端写操作脱离连接取消边界执行，并登记停机跟踪，确保落盘、回滚与广播完整收敛。
pub(super) async fn run_detached<F>(tasks: &Arc<crate::gateway::DetachedTasks>, fut: F) -> RpcResult
where
    F: std::future::Future<Output = RpcResult> + Send + 'static,
{
    let permit = tasks.track();
    join_detached(tokio::spawn(async move {
        let _permit = permit;
        fut.await
    }))
    .await
}

/// 先原子占位幂等键与参数指纹，再将占位句柄移入独立任务执行；断连只放弃等回包，服务端完成后自动封存结果。
pub(super) async fn run_detached_idempotent<F>(
    tasks: &Arc<crate::gateway::DetachedTasks>,
    cache: &Arc<IdempotencyCache>,
    key: Option<String>,
    fingerprint: String,
    fut: F,
) -> RpcResult
where
    F: std::future::Future<Output = RpcResult> + Send + 'static,
{
    let reservation = match cache.reserve(key, fingerprint).await {
        Ok(guard) => guard,
        Err(ReserveOutcome::Hit(cached)) => return RpcResult::Ok(cached),
        Err(ReserveOutcome::Conflict) => {
            return RpcResult::Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "幂等键已被不同参数的请求占用",
            ));
        }
    };
    run_detached(tasks, async move {
        let result = fut.await;
        if let RpcResult::Ok(reply) = &result {
            reservation.complete(reply);
        }
        result
    })
    .await
}

pub(super) fn idem_key(raw: Option<&str>, prefix: &str) -> Result<Option<String>, ErrorPayload> {
    let Some(trimmed) = raw.map(str::trim).filter(|k| !k.is_empty()) else {
        return Ok(None);
    };
    if trimmed.len() > MAX_IDEMPOTENCY_KEY_LEN {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            format!("幂等键长度超过 {MAX_IDEMPOTENCY_KEY_LEN} 字节上限"),
        ));
    }
    Ok(Some(format!("{prefix}:{trimmed}")))
}

pub(super) fn idem_fingerprint<T: serde::Serialize>(value: &T) -> String {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    hex::encode(Sha256::digest(bytes))
}

pub(super) enum ReserveOutcome {
    Hit(Box<Reply>),
    Conflict,
}

enum Entry {
    InFlight {
        fingerprint: String,
        tx: watch::Sender<Option<Reply>>,
    },
    Completed {
        at: Instant,
        fingerprint: String,
        bytes: usize,
        reply: Box<Reply>,
    },
}

#[derive(Default)]
struct CacheInner {
    entries: HashMap<String, Entry>,
    total_bytes: usize,
}

impl CacheInner {
    fn prune_expired(&mut self) {
        let mut removed_bytes = 0usize;
        self.entries.retain(|_, entry| match entry {
            Entry::Completed { at, bytes, .. } if at.elapsed() >= TTL => {
                removed_bytes = removed_bytes.saturating_add(*bytes);
                false
            }
            _ => true,
        });
        self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
    }

    fn evict_oldest_completed(&mut self) -> bool {
        let oldest = self
            .entries
            .iter()
            .filter_map(|(key, entry)| match entry {
                Entry::Completed { at, .. } => Some((key, *at)),
                Entry::InFlight { .. } => None,
            })
            .min_by_key(|(_, at)| *at)
            .map(|(key, _)| key.clone());
        let Some(key) = oldest else {
            return false;
        };
        if let Some(Entry::Completed { bytes, .. }) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(bytes);
        }
        true
    }
}

pub(crate) struct IdempotencyCache {
    inner: Mutex<CacheInner>,
}

pub(super) struct Reservation {
    cache: Arc<IdempotencyCache>,
    key: Option<String>,
    fingerprint: String,
}

impl IdempotencyCache {
    pub(super) fn new() -> Self {
        Self {
            inner: Mutex::default(),
        }
    }

    pub(super) async fn reserve(
        self: &Arc<Self>,
        key: Option<String>,
        fingerprint: String,
    ) -> Result<Reservation, ReserveOutcome> {
        while let Some(k) = &key {
            let mut waiter = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.prune_expired();
                match inner.entries.get(k) {
                    Some(Entry::Completed {
                        at,
                        fingerprint: existing_fp,
                        reply,
                        ..
                    }) if at.elapsed() < TTL => {
                        if existing_fp != &fingerprint {
                            return Err(ReserveOutcome::Conflict);
                        }
                        return Err(ReserveOutcome::Hit(reply.clone()));
                    }
                    Some(Entry::InFlight {
                        fingerprint: existing_fp,
                        tx,
                    }) => {
                        if existing_fp != &fingerprint {
                            return Err(ReserveOutcome::Conflict);
                        }
                        tx.subscribe()
                    }
                    _ => {
                        let inflight = inner
                            .entries
                            .values()
                            .filter(|e| matches!(e, Entry::InFlight { .. }))
                            .count();
                        if inflight >= MAX_INFLIGHT {
                            // 在途占位达上限时放弃缓存占位直接执行，避免断连重试打爆内存。
                            return Ok(Reservation {
                                cache: Arc::clone(self),
                                key: None,
                                fingerprint,
                            });
                        }
                        inner.entries.insert(
                            k.clone(),
                            Entry::InFlight {
                                fingerprint: fingerprint.clone(),
                                tx: watch::channel(None).0,
                            },
                        );
                        break;
                    }
                }
            };
            if waiter.changed().await.is_ok()
                && let Some(reply) = waiter.borrow().clone()
            {
                return Err(ReserveOutcome::Hit(Box::new(reply)));
            }
        }
        Ok(Reservation {
            cache: Arc::clone(self),
            key,
            fingerprint,
        })
    }
}

impl Reservation {
    pub(super) fn complete(mut self, reply: &Reply) {
        let Some(key) = self.key.take() else { return };
        let bytes = serde_json::to_vec(reply)
            .map(|v| v.len())
            .unwrap_or(MAX_SINGLE_ENTRY_BYTES + 1);
        let mut inner = self.cache.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.prune_expired();
        if bytes > MAX_SINGLE_ENTRY_BYTES {
            if let Some(Entry::InFlight { tx, .. }) = inner.entries.remove(&key) {
                let _ = tx.send(Some(reply.clone()));
            }
            return;
        }
        loop {
            let completed = inner
                .entries
                .values()
                .filter(|e| matches!(e, Entry::Completed { .. }))
                .count();
            if completed < MAX_COMPLETED && inner.total_bytes + bytes <= MAX_COMPLETED_BYTES {
                break;
            }
            if !inner.evict_oldest_completed() {
                break;
            }
        }
        inner.total_bytes = inner.total_bytes.saturating_add(bytes);
        if let Some(Entry::InFlight { tx, .. }) = inner.entries.insert(
            key,
            Entry::Completed {
                at: Instant::now(),
                fingerprint: self.fingerprint.clone(),
                bytes,
                reply: Box::new(reply.clone()),
            },
        ) {
            let _ = tx.send(Some(reply.clone()));
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(key) = &self.key {
            self.cache
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entries
                .remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_waiters_share_success_and_reject_mismatched_fingerprint() {
        let cache = Arc::new(IdempotencyCache::new());
        let reserve = |fp: &str| cache.reserve(Some("同键".into()), fp.to_owned());
        let first = reserve("fp-a").await.ok().unwrap();
        assert!(matches!(
            reserve("fp-b").await,
            Err(ReserveOutcome::Conflict)
        ));
        let mut next = std::pin::pin!(reserve("fp-a"));
        assert!(futures_util::poll!(&mut next).is_pending());
        drop(first);
        let retry = tokio::time::timeout(Duration::from_secs(1), next)
            .await
            .unwrap()
            .ok()
            .unwrap();
        let mut waiter = std::pin::pin!(reserve("fp-a"));
        assert!(futures_util::poll!(&mut waiter).is_pending());
        // 占位句柄可安全跨 tokio::spawn 移动并完成写入，唤醒并发等待者。
        tokio::spawn(async move {
            retry.complete(&Reply::Ok);
        })
        .await
        .unwrap();
        let shared = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap();
        assert!(matches!(shared, Err(ReserveOutcome::Hit(r)) if matches!(*r, Reply::Ok)));
        assert!(matches!(
            reserve("fp-a").await,
            Err(ReserveOutcome::Hit(r)) if matches!(*r, Reply::Ok)
        ));
        assert!(matches!(
            reserve("fp-b").await,
            Err(ReserveOutcome::Conflict)
        ));
    }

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
        let (code, _) = state
            .auth
            .create_pairing_code("Hub", &[], None)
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
            .create_pairing_code("Hub", &[], None)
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
}
