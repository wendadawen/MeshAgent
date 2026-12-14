//! 幂等请求按键原子占位。首个请求失败或取消时，Drop 同步释放占位，等待者重新竞争。
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mesh_protocol::Reply;
use tokio::sync::watch;

const MAX_COMPLETED: usize = 256;
const TTL: Duration = Duration::from_secs(300);

enum Entry {
    InFlight(watch::Sender<Option<Reply>>),
    Completed(Instant, Box<Reply>),
}

pub(crate) struct IdempotencyCache {
    entries: Mutex<HashMap<String, Entry>>,
}

pub(super) struct Reservation<'a> {
    cache: &'a IdempotencyCache,
    key: Option<String>,
}

impl IdempotencyCache {
    pub(super) fn new() -> Self {
        Self {
            entries: Mutex::default(),
        }
    }

    pub(super) async fn reserve(&self, key: Option<String>) -> Result<Reservation<'_>, Box<Reply>> {
        while let Some(k) = &key {
            let mut waiter = {
                let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
                match entries.get(k) {
                    Some(Entry::Completed(at, reply)) if at.elapsed() < TTL => {
                        return Err(reply.clone());
                    }
                    Some(Entry::InFlight(sender)) => sender.subscribe(),
                    _ => {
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
        Ok(Reservation { cache: self, key })
    }
}

impl Reservation<'_> {
    pub(super) fn complete(mut self, reply: &Reply) {
        let Some(key) = self.key.take() else { return };
        let mut entries = self.cache.entries.lock().unwrap_or_else(|e| e.into_inner());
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

impl Drop for Reservation<'_> {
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
        let cache = IdempotencyCache::new();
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
        retry.complete(&Reply::Ok);
        let shared = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap();
        assert!(matches!(shared, Err(r) if matches!(*r, Reply::Ok)));
        assert!(matches!(reserve().await, Err(r) if matches!(*r, Reply::Ok)));
    }
}
