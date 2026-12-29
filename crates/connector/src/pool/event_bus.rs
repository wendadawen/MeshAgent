//! 按 Hub 隔离的内部事件总线：单 Hub 突发洪泛仅裁剪自身队列，绝不冲掉其他健康 Hub 的可靠事件。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError, Weak};

use tokio::sync::{Notify, broadcast};

use crate::traits::HubEvent;

/// 单 Hub 内部事件队列上限（隔离洪泛与慢消费者）。
pub(crate) const EVENTS_BROADCAST_CAP: usize = 4096;

/// 附带连接槽位代际号的内部事件包：供桥接与通知消费者按 `active_gens` 彻底隔离删除后同 `hub_id` 重配的积压旧帧。
#[derive(Debug, Clone)]
pub(crate) struct StampedHubEvent {
    pub(crate) slot_gen: u64,
    pub(crate) event: HubEvent,
}

fn event_hub_id(event: &HubEvent) -> &str {
    match event {
        HubEvent::StateChanged { hub_id, .. }
        | HubEvent::Envelope { hub_id, .. }
        | HubEvent::StreamLagged { hub_id, .. } => hub_id,
    }
}

/// 单 Hub 连续出队配额（与桥接批处理上限对齐，兼顾批合并效率与多 Hub 公平防饿死）。
const FAIR_QUANTUM: usize = 32;

struct SubscriberInner {
    cap: usize,
    queues: HashMap<String, VecDeque<StampedHubEvent>>,
    round_robin: VecDeque<String>,
    current_hub: Option<String>,
    current_budget: usize,
    /// 本轮已发生溢出的 Hub（供消费侧在拍照对账前按需仅清理溢出 Hub 的旧尾帧，保留全部健康 Hub 事件）。
    overflowed_hubs: HashSet<String>,
    lagged_count: u64,
    closed: bool,
}

impl SubscriberInner {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            queues: HashMap::new(),
            round_robin: VecDeque::new(),
            current_hub: None,
            current_budget: 0,
            overflowed_hubs: HashSet::new(),
            lagged_count: 0,
            closed: false,
        }
    }

    fn push(&mut self, item: StampedHubEvent) {
        let hub_id = event_hub_id(&item.event).to_owned();
        let queue = self.queues.entry(hub_id.clone()).or_default();
        if queue.is_empty() && !self.round_robin.iter().any(|h| h == &hub_id) {
            self.round_robin.push_back(hub_id.clone());
        }
        if queue.len() >= self.cap {
            let _ = queue.pop_front();
            self.overflowed_hubs.insert(hub_id);
            self.lagged_count = self.lagged_count.saturating_add(1);
        }
        queue.push_back(item);
    }

    fn clear_overflowed_hubs(&mut self) -> HashSet<String> {
        let cleared = std::mem::take(&mut self.overflowed_hubs);
        self.lagged_count = 0;
        for hub_id in &cleared {
            self.queues.remove(hub_id);
            self.round_robin.retain(|h| h != hub_id);
            if self.current_hub.as_deref() == Some(hub_id.as_str()) {
                self.current_hub = None;
                self.current_budget = 0;
            }
        }
        cleared
    }

    fn pop_next(&mut self) -> Option<Result<StampedHubEvent, broadcast::error::RecvError>> {
        if self.lagged_count > 0 {
            let skipped = std::mem::take(&mut self.lagged_count);
            return Some(Err(broadcast::error::RecvError::Lagged(skipped)));
        }
        if self.current_budget > 0
            && let Some(hub_id) = self.current_hub.clone()
            && let Some(queue) = self.queues.get_mut(&hub_id)
            && let Some(item) = queue.pop_front()
        {
            self.current_budget -= 1;
            if queue.is_empty() {
                self.queues.remove(&hub_id);
                self.round_robin.retain(|h| h != &hub_id);
                self.current_hub = None;
                self.current_budget = 0;
            } else if self.current_budget == 0 {
                self.round_robin.retain(|h| h != &hub_id);
                self.round_robin.push_back(hub_id);
                self.current_hub = None;
            }
            return Some(Ok(item));
        }
        self.current_hub = None;
        self.current_budget = 0;
        while let Some(hub_id) = self.round_robin.pop_front() {
            if let Some(queue) = self.queues.get_mut(&hub_id)
                && let Some(item) = queue.pop_front()
            {
                if queue.is_empty() {
                    self.queues.remove(&hub_id);
                } else {
                    self.current_hub = Some(hub_id);
                    self.current_budget = FAIR_QUANTUM - 1;
                }
                return Some(Ok(item));
            }
        }
        self.closed
            .then_some(Err(broadcast::error::RecvError::Closed))
    }
}

struct SubscriberState {
    inner: StdMutex<SubscriberInner>,
    notify: Notify,
}

fn lock_unpoisoned<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 内部订阅者接收端：支持公平轮询多 Hub 队列并在单 Hub 溢出时隔离保护健康 Hub。
pub(crate) struct StampedReceiver {
    state: Arc<SubscriberState>,
}

impl StampedReceiver {
    pub(crate) async fn recv(&mut self) -> Result<StampedHubEvent, broadcast::error::RecvError> {
        loop {
            let notified = self.state.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(res) = lock_unpoisoned(&self.state.inner).pop_next() {
                return res;
            }
            notified.await;
        }
    }

    pub(crate) fn clear_overflowed_hubs(&mut self) -> HashSet<String> {
        lock_unpoisoned(&self.state.inner).clear_overflowed_hubs()
    }

    pub(crate) fn try_recv(&mut self) -> Result<StampedHubEvent, broadcast::error::TryRecvError> {
        match lock_unpoisoned(&self.state.inner).pop_next() {
            Some(Ok(item)) => Ok(item),
            Some(Err(broadcast::error::RecvError::Lagged(n))) => {
                Err(broadcast::error::TryRecvError::Lagged(n))
            }
            Some(Err(broadcast::error::RecvError::Closed)) => {
                Err(broadcast::error::TryRecvError::Closed)
            }
            None => Err(broadcast::error::TryRecvError::Empty),
        }
    }
}

struct BusInner {
    cap: usize,
    public: broadcast::Sender<HubEvent>,
    subscribers: StdMutex<Vec<Weak<SubscriberState>>>,
}

impl Drop for BusInner {
    fn drop(&mut self) {
        let subs = lock_unpoisoned(&self.subscribers);
        for weak in subs.iter() {
            if let Some(sub) = weak.upgrade() {
                lock_unpoisoned(&sub.inner).closed = true;
                sub.notify.notify_waiters();
            }
        }
    }
}

/// 统一事件总线：外部 `subscribe()` 保持标准广播接口，内部订阅按 Hub 独立排队隔离洪泛。
#[derive(Clone)]
pub(crate) struct EventBus {
    inner: Arc<BusInner>,
}

impl EventBus {
    pub(crate) fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        let (public, _) = broadcast::channel(cap);
        Self {
            inner: Arc::new(BusInner {
                cap,
                public,
                subscribers: StdMutex::new(Vec::new()),
            }),
        }
    }

    pub(crate) fn send(&self, slot_gen: u64, event: HubEvent) {
        if self.inner.public.receiver_count() > 0 {
            let _ = self.inner.public.send(event.clone());
        }
        let item = StampedHubEvent { slot_gen, event };
        let mut subs = lock_unpoisoned(&self.inner.subscribers);
        subs.retain(|weak| {
            let Some(sub) = weak.upgrade() else {
                return false;
            };
            lock_unpoisoned(&sub.inner).push(item.clone());
            sub.notify.notify_one();
            true
        });
    }

    pub(crate) fn subscribe_public(&self) -> broadcast::Receiver<HubEvent> {
        self.inner.public.subscribe()
    }

    pub(crate) fn subscribe_stamped(&self) -> StampedReceiver {
        let sub = Arc::new(SubscriberState {
            inner: StdMutex::new(SubscriberInner::new(self.inner.cap)),
            notify: Notify::new(),
        });
        lock_unpoisoned(&self.inner.subscribers).push(Arc::downgrade(&sub));
        StampedReceiver { state: sub }
    }
}
