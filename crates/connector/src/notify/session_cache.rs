//! 通知的会话归属、排队事实及各自的快照新鲜度。
use mesh_protocol::{CollabChild, CollabTurn, CollabTurnStatus, Session, SessionStatus, TurnKind};
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

use super::target::{MAX_TITLE_CHARS, sanitize_notice_text};

const MAX_SESSION_CACHE: usize = 512;

/// 结束回合时掌握的回合归属事实：区分已知回合、漏帧重同步后回合未知、及从未见过 `TurnStarted`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FinishedTurn {
    Known {
        kind: TurnKind,
        dispatched_collab: bool,
    },
    UnknownAfterResync,
    Unknown,
}

#[derive(Debug, Clone)]
struct ActiveTurnMeta {
    turn_id: String,
    kind: TurnKind,
    dispatched_collab: bool,
}

#[derive(Debug, Clone, Default)]
struct SessionMeta {
    title: Option<String>,
    /// 真实父会话归属：仅来自协议 `Session.parent_id` 或协作快照，绝不根据标题或正文猜测。
    parent_id: Option<String>,
    status: SessionStatus,
    archived: bool,
    /// 队列与会话快照分开维护游标，空队列也是一条权威记录。
    queue_seq: u64,
    updated_at: Option<i64>,
    has_queued: bool,
    /// 队列是否处于搁置态（自动续跑暂停时不再因队列或子会话静音父完成提醒）。
    queue_held: bool,
    /// 当前会话最近一次观测到的活跃回合（区分用户直聊、手动压缩与协作唤醒）。
    active_turn: Option<ActiveTurnMeta>,
    /// 仅子会话使用：当前父派工的活跃协作轮次 ID。
    running_collab_turn: Option<String>,
    /// 仅子会话使用：明确标记当前运行态是否属于父派工协作（`Some(false)` 表示非阻塞或已结协作）。
    collab_active: Option<bool>,
    /// 最近一次已知权威序号，防止乱序或较旧的 `SessionUpdated` 倒灌覆盖新状态。
    last_seq: u64,
    /// 经历 `StreamResync`/`Lagged` 易失态清空后标记当前活跃回合来源未知，避免忙碌子会话误吞父直聊完成通知。
    resynced: bool,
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

    pub(super) fn record_collab_child(
        &mut self,
        parent_id: Option<&str>,
        c: &CollabChild,
        parent_seq: Option<u64>,
    ) {
        let sid = c.child_id.trim();
        if sid.is_empty() {
            return;
        }
        let resolved_parent = parent_id
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .or_else(|| {
                c.turns.iter().find_map(|t| {
                    let p = t.parent_id.trim();
                    (!p.is_empty()).then_some(p)
                })
            });
        let turn_seq = c
            .turns
            .iter()
            .filter_map(|t| t.end_seq.or(t.start_seq))
            .max()
            .unwrap_or(0);
        let entry = self.get_mut(sid);
        // CollabChild 无 updated_at 字段：仅当携带明确更旧的详情游标 parent_seq 时拒绝倒灌，
        // 绝不因 updated_at 为 None 或协作轮次 created_at 早于会话 updated_at 而丢弃自愈。
        if let Some(p_seq) = parent_seq
            && p_seq > 0
            && turn_seq.max(p_seq) < entry.last_seq
        {
            return;
        }
        if !c.title.trim().is_empty() {
            entry.title = Some(c.title.clone());
        }
        if let Some(p) = resolved_parent {
            entry.parent_id = Some(p.to_owned());
        }
        entry.status = c.status;
        entry.archived = c.archived;
        entry.last_seq = entry.last_seq.max(turn_seq);
        if !is_busy(c.status) || c.archived {
            entry.running_collab_turn = None;
            entry.collab_active = None;
        } else if let Some(running) = c
            .turns
            .iter()
            .rev()
            .find(|t| t.status == CollabTurnStatus::Running)
        {
            entry.running_collab_turn = Some(running.turn_id.trim().to_owned());
            entry.collab_active = Some(true);
        } else if !c.turns.is_empty() {
            entry.running_collab_turn = None;
            entry.collab_active = Some(false);
        }
        if entry.archived {
            entry.active_turn = None;
            entry.resynced = false;
            entry.has_queued = false;
            entry.queue_held = false;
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
        // 无游标 RPC 快照允许同毫秒或更晚的时间戳自愈更新，仅拒绝严格更早的旧时间戳。
        if incoming.last_seq == 0 {
            if let (Some(in_ts), Some(cur_ts)) = (incoming.updated_at, entry.updated_at)
                && in_ts < cur_ts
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
        entry.updated_at = entry.updated_at.max(incoming.updated_at);
        entry.last_seq = entry.last_seq.max(incoming.last_seq);
        if !is_busy(entry.status) || entry.archived {
            entry.running_collab_turn = None;
            entry.collab_active = None;
        }
        // Idle 快照先于 TurnFinished 到达，保留本轮派工记录直到同一轮真正结束。
        if entry.archived {
            entry.active_turn = None;
            entry.resynced = false;
        }
        if entry.archived && incoming.last_seq >= entry.queue_seq {
            entry.has_queued = false;
            entry.queue_held = false;
            entry.queue_seq = incoming.last_seq;
        }
    }

    pub(super) fn record_queue(
        &mut self,
        session_id: Option<&str>,
        has_queued: bool,
        held: bool,
        seq: Option<u64>,
    ) {
        let Some(sid) = session_id.map(str::trim).filter(|sid| !sid.is_empty()) else {
            return;
        };
        let entry = self.get_mut(sid);
        let seq = seq.unwrap_or_default();
        if seq < entry.queue_seq {
            return;
        }
        entry.has_queued = has_queued && !held && !entry.archived;
        entry.queue_held = held && !entry.archived;
        entry.queue_seq = seq;
    }

    pub(super) fn record_turn_started(
        &mut self,
        session_id: Option<&str>,
        turn_id: &str,
        kind: TurnKind,
        seq: Option<u64>,
    ) {
        let Some(sid) = session_id.map(str::trim).filter(|sid| !sid.is_empty()) else {
            return;
        };
        let entry = self.get_mut(sid);
        if let Some(s) = seq {
            entry.last_seq = entry.last_seq.max(s);
        }
        entry.resynced = false;
        entry.active_turn = Some(ActiveTurnMeta {
            turn_id: turn_id.trim().to_owned(),
            kind,
            dispatched_collab: false,
        });
    }

    pub(super) fn record_collab_turn(&mut self, turn: &CollabTurn, seq: Option<u64>) {
        let parent_id = turn.parent_id.trim();
        let child_id = turn.child_id.trim();
        let turn_id = turn.turn_id.trim();
        if !child_id.is_empty() {
            let child = self.get_mut(child_id);
            if let Some(s) = seq {
                child.last_seq = child.last_seq.max(s);
            }
            if !parent_id.is_empty() {
                child.parent_id = Some(parent_id.to_owned());
            }
            match turn.status {
                CollabTurnStatus::Running => {
                    child.running_collab_turn = Some(turn_id.to_owned());
                    child.collab_active = Some(true);
                }
                CollabTurnStatus::Done
                | CollabTurnStatus::Error
                | CollabTurnStatus::Interrupted => {
                    if child.running_collab_turn.is_none()
                        || child.running_collab_turn.as_deref() == Some(turn_id)
                    {
                        child.running_collab_turn = None;
                        child.collab_active = Some(false);
                    }
                }
            }
        }
        if turn.status == CollabTurnStatus::Running
            && !parent_id.is_empty()
            && let Some(parent) = self.sessions.get_mut(parent_id)
        {
            if let Some(s) = seq {
                parent.last_seq = parent.last_seq.max(s);
            }
            if let Some(active) = parent.active_turn.as_mut() {
                active.dispatched_collab = true;
            }
        }
    }

    pub(super) fn take_finished_turn(
        &mut self,
        session_id: Option<&str>,
        turn_id: &str,
    ) -> FinishedTurn {
        let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return FinishedTurn::Unknown;
        };
        let Some(meta) = self.sessions.get_mut(sid) else {
            return FinishedTurn::Unknown;
        };
        let clean = turn_id.trim();
        if !clean.is_empty() && meta.running_collab_turn.as_deref() == Some(clean) {
            meta.running_collab_turn = None;
            meta.collab_active = Some(false);
        }
        if meta
            .active_turn
            .as_ref()
            .is_some_and(|t| !clean.is_empty() && !t.turn_id.is_empty() && t.turn_id != clean)
        {
            return FinishedTurn::Unknown;
        }
        let was_resynced = std::mem::take(&mut meta.resynced);
        let Some(active) = meta.active_turn.take() else {
            return if was_resynced {
                FinishedTurn::UnknownAfterResync
            } else {
                FinishedTurn::Unknown
            };
        };
        FinishedTurn::Known {
            kind: active.kind,
            dispatched_collab: active.dispatched_collab,
        }
    }

    /// 漏帧（`StreamResync` / `RecvError::Lagged`）后清理易脏的排队与运行态缓存并复位游标，
    /// 保留标题、父子归属与归档标记以持续提供正确标题与子会话降噪。
    pub(super) fn reset_volatile_state(&mut self) {
        for meta in self.sessions.values_mut() {
            meta.has_queued = false;
            meta.queue_held = false;
            meta.queue_seq = 0;
            meta.last_seq = 0;
            meta.active_turn = None;
            meta.running_collab_turn = None;
            meta.collab_active = None;
            meta.resynced = true;
            if is_busy(meta.status) {
                meta.status = SessionStatus::Idle;
            }
        }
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

    pub(super) fn has_pending_followup(
        &self,
        session_id: Option<&str>,
        finished_turn: FinishedTurn,
    ) -> bool {
        let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        if let Some(meta) = self.sessions.get(sid) {
            if meta.has_queued {
                return true;
            }
            if meta.queue_held {
                return false;
            }
        }
        // 用户直聊、手动压缩或重同步丢失回合来源时，不受后台忙碌子会话误静音。
        if matches!(
            finished_turn,
            FinishedTurn::Known {
                kind: TurnKind::Chat | TurnKind::Compact,
                dispatched_collab: false,
            } | FinishedTurn::UnknownAfterResync
        ) {
            return false;
        }
        self.has_blocking_busy_child(sid)
    }

    fn has_blocking_busy_child(&self, parent_sid: &str) -> bool {
        self.sessions.values().any(|meta| {
            if meta.archived
                || meta.parent_id.as_deref() != Some(parent_sid)
                || !is_busy(meta.status)
            {
                return false;
            }
            if meta.collab_active == Some(false) {
                return false;
            }
            if let Some(active) = meta.active_turn.as_ref()
                && meta.running_collab_turn.as_deref() != Some(active.turn_id.as_str())
            {
                return false;
            }
            true
        })
    }

    pub(super) fn title_for(&self, session_id: Option<&str>) -> String {
        session_id
            .map(str::trim)
            .and_then(|sid| self.sessions.get(sid))
            .and_then(|meta| meta.title.as_deref())
            .map(|title| sanitize_notice_text(title, MAX_TITLE_CHARS))
            .filter(|title| !title.is_empty())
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
    pub(super) fn get(&self, key: &K) -> Option<&V> {
        self.map.get(key)
    }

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

    pub(super) fn retain(&mut self, mut pred: impl FnMut(&K) -> bool) {
        self.inner.retain(|k, _| pred(k));
    }
}
