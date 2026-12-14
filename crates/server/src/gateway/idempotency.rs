//! 幂等请求按键原子占位。首个请求失败或取消时，Drop 同步释放占位，等待者重新竞争。
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mesh_protocol::Reply;
use tokio::sync::watch;

const MAX_COMPLETED: usize = 256;
const MAX_INFLIGHT: usize = 256;
const TTL: Duration = Duration::from_secs(300);

enum Entry {
    InFlight(watch::Sender<Option<Reply>>),
    Completed(Instant, Box<Reply>),
}

pub(crate) struct IdempotencyCache {
    entries: Mutex<HashMap<String, Entry>>,
}

pub(super) struct Reservation {
    cache: Arc<IdempotencyCache>,
    key: Option<String>,
}

impl IdempotencyCache {
    pub(super) fn new() -> Self {
        Self {
            entries: Mutex::default(),
        }
    }

    pub(super) async fn reserve(
        self: &Arc<Self>,
        key: Option<String>,
    ) -> Result<Reservation, Box<Reply>> {
        while let Some(k) = &key {
            let mut waiter = {
                let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
                entries.retain(
                    |_, entry| !matches!(entry, Entry::Completed(at, _) if at.elapsed() >= TTL),
                );
                match entries.get(k) {
                    Some(Entry::Completed(at, reply)) if at.elapsed() < TTL => {
                        return Err(reply.clone());
                    }
                    Some(Entry::InFlight(sender)) => sender.subscribe(),
                    _ => {
                        let inflight = entries
                            .values()
                            .filter(|e| matches!(e, Entry::InFlight(_)))
                            .count();
                        if inflight >= MAX_INFLIGHT {
                            // 在途占位达上限时放弃缓存占位直接执行，避免断连重试打爆内存。
                            return Ok(Reservation {
                                cache: Arc::clone(self),
                                key: None,
                            });
                        }
                        entries.insert(k.clone(), Entry::InFlight(watch::channel(None).0));
                        break;
                    }
                }
            };
            if waiter.changed().await.is_ok()
                && let Some(reply) = waiter.borrow().clone()
            {
                return Err(Box::new(reply));
            }
        }
        Ok(Reservation {
            cache: Arc::clone(self),
            key,
        })
    }
}

impl Reservation {
    pub(super) fn complete(mut self, reply: &Reply) {
        let Some(key) = self.key.take() else { return };
        let mut entries = self.cache.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, entry| !matches!(entry, Entry::Completed(at, _) if at.elapsed() >= TTL));
        let mut completed = 0;
        let oldest = entries
            .iter()
            .filter_map(|(key, entry)| match entry {
                Entry::Completed(at, _) => {
                    completed += 1;
                    Some((key, at))
                }
                Entry::InFlight(_) => None,
            })
            .min_by_key(|(_, at)| *at)
            .map(|(key, _)| key.clone());
        if completed >= MAX_COMPLETED
            && let Some(oldest) = oldest
        {
            entries.remove(&oldest);
        }
        if let Some(Entry::InFlight(tx)) = entries.insert(
            key,
            Entry::Completed(Instant::now(), Box::new(reply.clone())),
        ) {
            let _ = tx.send(Some(reply.clone()));
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(key) = &self.key {
            self.cache
                .entries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_waiters_share_success_and_retry_after_cancellation() {
        let cache = Arc::new(IdempotencyCache::new());
        let reserve = || cache.reserve(Some("同键".into()));
        let first = reserve().await.unwrap();
        let mut next = std::pin::pin!(reserve());
        assert!(futures_util::poll!(&mut next).is_pending());
        drop(first);
        let retry = tokio::time::timeout(Duration::from_secs(1), next)
            .await
            .unwrap()
            .unwrap();
        let mut waiter = std::pin::pin!(reserve());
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
        assert!(matches!(shared, Err(r) if matches!(*r, Reply::Ok)));
        assert!(matches!(reserve().await, Err(r) if matches!(*r, Reply::Ok)));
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
}
