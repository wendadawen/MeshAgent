//! 通知的会话归属、排队事实及各自的快照新鲜度。
use mesh_protocol::{CollabChild, Session, SessionStatus};
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
const MAX_SESSION_CACHE: usize = 512;

#[derive(Debug, Clone, Default)]
struct SessionMeta {
    title: Option<String>,
    /// 真实父会话归属：仅来自协议 `Session.parent_id`，绝不根据标题或正文猜测。
    parent_id: Option<String>,
    status: SessionStatus,
    archived: bool,
    /// 队列与会话快照分开维护游标，空队列也是一条权威记录。
    queue_seq: u64,
    updated_at: Option<i64>,
    has_queued: bool,
    /// 最近一次已知权威序号，防止乱序或较旧的 `SessionUpdated` 倒灌覆盖新状态。
    last_seq: u64,
    touched: u64,
}

fn is_busy(status: SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::Running | SessionStatus::WaitingApproval
    )
}

#[derive(Default)]
pub(super) struct SessionCache {
    sessions: HashMap<String, SessionMeta>,
    touch_clock: u64,
}

impl SessionCache {
    fn next_touch(&mut self) -> u64 {
        self.touch_clock = self.touch_clock.saturating_add(1);
        self.touch_clock
    }

    fn evict_sessions_if_full(&mut self) {
        if self.sessions.len() < MAX_SESSION_CACHE {
            return;
        }
        // 优先淘汰已归档与最久未活跃的会话，避免误删当前活跃子会话归属或排队事实。
        let mut order: Vec<(bool, bool, u64, String)> = self
            .sessions
            .iter()
            .map(|(id, meta)| {
                let active = !meta.archived && (meta.has_queued || is_busy(meta.status));
                (!meta.archived, active, meta.touched, id.clone())
            })
            .collect();
        order.sort_unstable();
        for (_, _, _, old_id) in order.into_iter().take(MAX_SESSION_CACHE / 2) {
            self.sessions.remove(&old_id);
        }
    }

    pub(super) fn record_session(&mut self, s: &Session, seq: Option<u64>) {
        self.record_meta(
            &s.id,
            &s.title,
            SessionMeta {
                parent_id: s.parent_id.clone(),
                status: s.status,
                archived: s.archived,
                updated_at: Some(s.updated_at),
                last_seq: seq.unwrap_or_default(),
                ..SessionMeta::default()
            },
        );
    }

    pub(super) fn record_collab_child(&mut self, parent_id: &str, c: &CollabChild) {
        if !parent_id.trim().is_empty() {
            self.record_meta(
                &c.child_id,
                &c.title,
                SessionMeta {
                    parent_id: Some(parent_id.to_owned()),
                    status: c.status,
                    archived: c.archived,
                    ..SessionMeta::default()
                },
            );
        }
    }

    fn get_mut(&mut self, sid: &str) -> &mut SessionMeta {
        if !self.sessions.contains_key(sid) {
            self.evict_sessions_if_full();
        }
        let touched = self.next_touch();
        let entry = self.sessions.entry(sid.to_owned()).or_default();
        entry.touched = touched;
        entry
    }

    fn record_meta(&mut self, raw_sid: &str, title: &str, mut incoming: SessionMeta) {
        let sid = raw_sid.trim();
        if sid.is_empty() {
            return;
        }
        let entry = self.get_mut(sid);
        // 旧版无游标 RPC 仅可用更晚的会话时间戳更新实时元信息；子项快照只作冷启动补全。
        if incoming.last_seq == 0 {
            if incoming.updated_at < entry.updated_at
                || (entry.last_seq > 0 && incoming.updated_at <= entry.updated_at)
            {
                return;
            }
        } else if incoming.last_seq < entry.last_seq {
            return;
        }
        if !title.trim().is_empty() {
            entry.title = Some(title.to_owned());
        }
        entry.parent_id = incoming
            .parent_id
            .take()
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty());
        entry.status = incoming.status;
        entry.archived = incoming.archived;
        entry.updated_at = incoming.updated_at;
        entry.last_seq = entry.last_seq.max(incoming.last_seq);
        if entry.archived && incoming.last_seq >= entry.queue_seq {
            entry.has_queued = false;
            entry.queue_seq = incoming.last_seq;
        }
    }

    pub(super) fn record_queue(
        &mut self,
        session_id: Option<&str>,
        has_queued: bool,
        seq: Option<u64>,
    ) {
        let Some(sid) = session_id.map(str::trim).filter(|sid| !sid.is_empty()) else {
            return;
        };
        let entry = self.get_mut(sid);
        let seq = seq.unwrap_or_default();
        if seq < entry.queue_seq || (entry.queue_seq > 0 && seq == entry.queue_seq) {
            return;
        }
        entry.has_queued = has_queued && !entry.archived;
        entry.queue_seq = seq;
    }

    pub(super) fn archived(&self, sid: Option<&str>) -> bool {
        sid.and_then(|id| self.sessions.get(id.trim()))
            .is_some_and(|m| m.archived)
    }

    pub(super) fn is_known_child(&self, session_id: Option<&str>) -> bool {
        session_id
            .map(str::trim)
            .and_then(|sid| self.sessions.get(sid))
            .is_some_and(|meta| meta.parent_id.is_some())
    }

    pub(super) fn has_pending_followup(&self, session_id: Option<&str>) -> bool {
        let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        self.sessions.get(sid).is_some_and(|meta| meta.has_queued)
            || self.sessions.values().any(|meta| {
                !meta.archived && meta.parent_id.as_deref() == Some(sid) && is_busy(meta.status)
            })
    }

    pub(super) fn title_for(&self, session_id: Option<&str>) -> String {
        session_id
            .map(str::trim)
            .and_then(|sid| self.sessions.get(sid))
            .and_then(|meta| meta.title.as_deref())
            .filter(|title| !title.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "MeshAgent".to_owned())
    }
}

/// 有界 FIFO 键值映射：O(1) 判重与按水位更新，淘汰最旧键避免无界增长或误删刚发生的事件键。
#[derive(Debug)]
pub(super) struct BoundedKeyMap<K, V> {
    map: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K, V> Default for BoundedKeyMap<K, V> {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl<K: Eq + Hash + Clone, V> BoundedKeyMap<K, V> {
    pub(super) fn contains_key(&self, key: &K) -> bool {
        self.map.contains_key(key)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.order
            .iter()
            .filter_map(|k| self.map.get(k).map(|v| (k, v)))
    }

    pub(super) fn retain(&mut self, mut pred: impl FnMut(&K, &V) -> bool) {
        self.map.retain(|k, v| pred(k, v));
        self.order.retain(|k| self.map.contains_key(k));
    }

    pub(super) fn insert_new(&mut self, key: K, value: V, limit: usize) -> bool {
        if self.map.contains_key(&key) {
            return false;
        }
        self.map.insert(key.clone(), value);
        self.order.push_back(key);
        self.evict_excess(limit);
        true
    }

    fn evict_excess(&mut self, limit: usize) {
        while self.order.len() > limit {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
    }
}

impl<K: Eq + Hash + Clone> BoundedKeyMap<K, u64> {
    /// 写入或仅向更大序号水位推进，避免旧快照回写降级较新的实时水位。
    pub(super) fn upsert_max(&mut self, key: K, seq: u64, limit: usize) {
        if let Some(existing) = self.map.get_mut(&key) {
            *existing = (*existing).max(seq);
            return;
        }
        self.map.insert(key.clone(), seq);
        self.order.push_back(key);
        self.evict_excess(limit);
    }
}

/// 有界 FIFO 去重键集合：基于 [`BoundedKeyMap`] 实现 O(1) 判重与有序淘汰。
#[derive(Debug)]
pub(super) struct BoundedKeySet<K> {
    inner: BoundedKeyMap<K, ()>,
}

impl<K> Default for BoundedKeySet<K> {
    fn default() -> Self {
        Self {
            inner: BoundedKeyMap::default(),
        }
    }
}

impl<K: Eq + Hash + Clone> BoundedKeySet<K> {
    pub(super) fn contains(&self, key: &K) -> bool {
        self.inner.contains_key(key)
    }

    pub(super) fn insert(&mut self, key: K, limit: usize) -> bool {
        self.inner.insert_new(key, (), limit)
    }
}
