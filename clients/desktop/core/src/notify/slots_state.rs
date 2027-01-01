//! 桌面端通知槽位状态追踪：水位线 `last_seen_seq`、Hub 代际、断流代际、已归档会话、已解决请求与提问 `deferred` 属性（LRU/FIFO 有界淘汰，绝不全量清空）。

use std::collections::{HashMap, HashSet, VecDeque};

use mesh_connector::notify::{NotifyTarget, NotifyTargetKind};

const MAX_TRACKED_STATE: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum DecisionKind {
    Approval,
    Question,
}

impl DecisionKind {
    pub(super) fn from_target_kind(kind: NotifyTargetKind) -> Option<Self> {
        match kind {
            NotifyTargetKind::Approval => Some(Self::Approval),
            NotifyTargetKind::Question => Some(Self::Question),
            _ => None,
        }
    }
}

type SessionKey = (String, String);
type RequestKey = (String, Option<String>, DecisionKind, String);
type QuestionKey = (String, Option<String>, String);

struct BoundedSet<T> {
    set: HashSet<T>,
    order: VecDeque<T>,
}

impl<T> Default for BoundedSet<T> {
    fn default() -> Self {
        Self {
            set: HashSet::new(),
            order: VecDeque::new(),
        }
    }
}

impl<T: Clone + Eq + std::hash::Hash> BoundedSet<T> {
    fn insert(&mut self, value: T) {
        if self.set.contains(&value) {
            self.order.retain(|item| item != &value);
            self.order.push_back(value);
            return;
        }
        while self.set.len() >= MAX_TRACKED_STATE {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.set.remove(&oldest);
        }
        self.order.push_back(value.clone());
        self.set.insert(value);
    }

    fn remove(&mut self, value: &T) {
        if self.set.remove(value) {
            self.order.retain(|item| item != value);
        }
    }

    fn contains(&self, value: &T) -> bool {
        self.set.contains(value)
    }

    fn retain(&mut self, mut pred: impl FnMut(&T) -> bool) {
        self.set.retain(|item| pred(item));
        self.order.retain(|item| self.set.contains(item));
    }
}

struct BoundedMap<K, V> {
    map: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K, V> Default for BoundedMap<K, V> {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl<K: Clone + Eq + std::hash::Hash, V> BoundedMap<K, V> {
    fn insert(&mut self, key: K, value: V) {
        if let Some(existing) = self.map.get_mut(&key) {
            *existing = value;
            self.order.retain(|item| item != &key);
            self.order.push_back(key);
            return;
        }
        while self.map.len() >= MAX_TRACKED_STATE {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.map.insert(key, value);
    }

    fn remove(&mut self, key: &K) {
        if self.map.remove(key).is_some() {
            self.order.retain(|item| item != key);
        }
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.map.get(key)
    }

    fn retain(&mut self, mut pred: impl FnMut(&K, &mut V) -> bool) {
        self.map.retain(|k, v| pred(k, v));
        self.order.retain(|k| self.map.contains_key(k));
    }
}

/// 断流发起 `ListPending` 前锁存的快照：确保对账只处理发起前已存在的旧通知与有效代际未变的请求。
pub(in crate::notify) struct LagSnapshot {
    pub(super) lag_epoch: u64,
    pub(super) decision_gens: HashMap<String, (Option<String>, DecisionKind, String, Option<u64>)>,
    pub(super) question_gens: Vec<(Option<String>, String, u64)>,
}

#[derive(Default)]
pub(super) struct SlotGuardState {
    last_seen_seq: HashMap<String, u64>,
    hub_epochs: HashMap<String, u64>,
    lag_epochs: HashMap<String, u64>,
    request_gen: u64,
    request_gens: BoundedMap<RequestKey, u64>,
    archived_sessions: BoundedSet<SessionKey>,
    // 同一会话只允许最新、尚未读过的轮次投递信息卡。
    latest_finish: BoundedMap<SessionKey, Option<String>>,
    resolved_requests: BoundedSet<RequestKey>,
    deferred_questions: BoundedMap<QuestionKey, (bool, u64)>,
}

impl SlotGuardState {
    pub(super) fn hub_epoch(&self, hub_id: &str) -> u64 {
        self.hub_epochs.get(hub_id).copied().unwrap_or(0)
    }

    pub(super) fn last_seq(&self, hub_id: &str) -> u64 {
        self.last_seen_seq.get(hub_id).copied().unwrap_or(0)
    }

    /// 严格丢弃低于当前水位线的旧事件；相等或更高水位则推进并放行。
    pub(super) fn accept_seq(&mut self, hub_id: &str, seq: u64) -> bool {
        if seq == 0 {
            return true;
        }
        let prev = self.last_seen_seq.get(hub_id).copied().unwrap_or(0);
        if seq < prev {
            return false;
        }
        self.last_seen_seq.insert(hub_id.to_owned(), seq);
        true
    }

    pub(super) fn record_finish(&mut self, hub_id: &str, sid: &str, turn_id: Option<&str>) {
        self.latest_finish
            .insert((hub_id.into(), sid.into()), turn_id.map(str::to_owned));
    }

    pub(super) fn is_target_blocked(&self, target: &NotifyTarget) -> bool {
        if matches!(
            target.kind,
            NotifyTargetKind::Done | NotifyTargetKind::Failed
        ) && let Some(sid) = &target.session_id
            && let Some(latest) = self
                .latest_finish
                .get(&(target.hub_id.clone(), sid.clone()))
            && (latest.is_none() || *latest != target.turn_id)
        {
            return true;
        }
        if let Some(sid) = target.session_id.as_deref()
            && self
                .archived_sessions
                .contains(&(target.hub_id.clone(), sid.to_owned()))
        {
            return true;
        }
        if let Some(kind) = DecisionKind::from_target_kind(target.kind)
            && let Some(req_id) = target.request_id.as_deref()
        {
            let clean = req_id.trim();
            if !clean.is_empty() {
                let exact = (
                    target.hub_id.clone(),
                    target.session_id.clone(),
                    kind,
                    clean.to_owned(),
                );
                let any_sid = (target.hub_id.clone(), None, kind, clean.to_owned());
                if self.resolved_requests.contains(&exact)
                    || self.resolved_requests.contains(&any_sid)
                {
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn clear_hub(&mut self, hub_id: &str) {
        let next_epoch = self.hub_epoch(hub_id).wrapping_add(1);
        self.hub_epochs.insert(hub_id.to_owned(), next_epoch);
        self.last_seen_seq.remove(hub_id);
        self.lag_epochs.remove(hub_id);
        self.request_gens.retain(|(h, _, _, _), _| h != hub_id);
        self.latest_finish.retain(|(h, _), _| h != hub_id);
        self.archived_sessions.retain(|(h, _)| h != hub_id);
        self.resolved_requests.retain(|(h, _, _, _)| h != hub_id);
        self.deferred_questions.retain(|(h, _, _), _| h != hub_id);
    }

    pub(super) fn current_request_gen(
        &self,
        hub_id: &str,
        session_id: Option<&str>,
        kind: DecisionKind,
        request_id: &str,
    ) -> Option<u64> {
        self.request_gens
            .get(&(
                hub_id.to_owned(),
                session_id.map(str::to_owned),
                kind,
                request_id.trim().to_owned(),
            ))
            .copied()
    }

    pub(super) fn begin_stream_lag(
        &mut self,
        hub_id: &str,
        latest_seq: u64,
        decision_gens: HashMap<String, (Option<String>, DecisionKind, String, Option<u64>)>,
    ) -> LagSnapshot {
        let prev = self.last_seen_seq.get(hub_id).copied().unwrap_or(0);
        if latest_seq > prev {
            self.last_seen_seq.insert(hub_id.to_owned(), latest_seq);
        }
        let lag_epoch = self
            .lag_epochs
            .get(hub_id)
            .copied()
            .unwrap_or(0)
            .wrapping_add(1);
        self.lag_epochs.insert(hub_id.to_owned(), lag_epoch);
        let question_gens = self
            .deferred_questions
            .map
            .iter()
            .filter(|((h, _, _), _)| h == hub_id)
            .map(|((_, sid, qid), &(_, rgen))| (sid.clone(), qid.clone(), rgen))
            .collect();
        LagSnapshot {
            lag_epoch,
            decision_gens,
            question_gens,
        }
    }

    pub(super) fn lag_epoch_matches(&self, hub_id: &str, lag_epoch: u64) -> bool {
        self.lag_epochs.get(hub_id).copied().unwrap_or(0) == lag_epoch
    }

    pub(super) fn mark_archived(&mut self, hub_id: &str, session_id: &str) {
        self.archived_sessions
            .insert((hub_id.to_owned(), session_id.to_owned()));
    }

    pub(super) fn mark_unarchived(&mut self, hub_id: &str, session_id: &str) {
        self.archived_sessions
            .remove(&(hub_id.to_owned(), session_id.to_owned()));
    }

    pub(super) fn mark_requested(
        &mut self,
        hub_id: &str,
        session_id: Option<&str>,
        kind: DecisionKind,
        request_id: &str,
        deferred: Option<bool>,
    ) {
        let clean = request_id.trim();
        if clean.is_empty() {
            return;
        }
        let sid = session_id.map(str::to_owned);
        self.resolved_requests
            .remove(&(hub_id.to_owned(), sid.clone(), kind, clean.to_owned()));
        if sid.is_some() {
            self.resolved_requests
                .remove(&(hub_id.to_owned(), None, kind, clean.to_owned()));
        }
        self.request_gen = self.request_gen.wrapping_add(1);
        if self.request_gen == 0 {
            self.request_gen = 1;
        }
        let rgen = self.request_gen;
        self.request_gens.insert(
            (hub_id.to_owned(), sid.clone(), kind, clean.to_owned()),
            rgen,
        );
        if kind == DecisionKind::Question
            && let Some(is_deferred) = deferred
        {
            self.deferred_questions.insert(
                (hub_id.to_owned(), sid, clean.to_owned()),
                (is_deferred, rgen),
            );
        }
    }

    pub(super) fn mark_resolved(
        &mut self,
        hub_id: &str,
        session_id: Option<&str>,
        kind: DecisionKind,
        request_id: &str,
    ) {
        let clean = request_id.trim();
        if clean.is_empty() {
            return;
        }
        let key = (
            hub_id.to_owned(),
            session_id.map(str::to_owned),
            kind,
            clean.to_owned(),
        );
        self.resolved_requests.insert(key.clone());
        self.request_gens.remove(&key);
        if kind == DecisionKind::Question {
            self.deferred_questions.remove(&(
                hub_id.to_owned(),
                session_id.map(str::to_owned),
                clean.to_owned(),
            ));
        }
    }

    pub(super) fn is_question_deferred(
        &self,
        hub_id: &str,
        session_id: &str,
        request_id: Option<&str>,
    ) -> bool {
        request_id.is_some_and(|req| {
            self.deferred_questions
                .get(&(
                    hub_id.to_owned(),
                    Some(session_id.to_owned()),
                    req.trim().to_owned(),
                ))
                .is_some_and(|&(is_def, _)| is_def)
        })
    }

    pub(super) fn prune_session_questions(
        &mut self,
        hub_id: &str,
        session_id: &str,
        remove_all: bool,
    ) {
        self.deferred_questions
            .retain(|(h, s, _), &mut (is_def, _)| {
                !(h == hub_id && s.as_deref() == Some(session_id) && (remove_all || !is_def))
            });
    }

    /// 仅移除快照内代际未变且已不在服务端 `ListPending` 中的旧提问记录，绝不抹掉往返期间新到达提问的 `deferred` 标志。
    pub(super) fn prune_snapshot_questions(
        &mut self,
        hub_id: &str,
        snapshot_gens: &[(Option<String>, String, u64)],
        live_questions: &HashSet<(Option<String>, String)>,
    ) {
        for (sid, qid, snap_gen) in snapshot_gens {
            if live_questions.contains(&(sid.clone(), qid.clone())) {
                continue;
            }
            let key = (hub_id.to_owned(), sid.clone(), qid.clone());
            if self
                .deferred_questions
                .get(&key)
                .is_some_and(|&(_, cur)| cur == *snap_gen)
            {
                self.deferred_questions.remove(&key);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn has_question_deferred_entry(
        &self,
        hub_id: &str,
        session_id: Option<&str>,
        qid: &str,
    ) -> Option<bool> {
        self.deferred_questions
            .get(&(
                hub_id.to_owned(),
                session_id.map(str::to_owned),
                qid.to_owned(),
            ))
            .map(|&(is_def, _)| is_def)
    }

    #[cfg(test)]
    pub(super) fn is_archived(&self, hub_id: &str, session_id: &str) -> bool {
        self.archived_sessions
            .contains(&(hub_id.to_owned(), session_id.to_owned()))
    }

    #[cfg(test)]
    pub(super) fn is_resolved(
        &self,
        hub_id: &str,
        session_id: Option<&str>,
        kind: DecisionKind,
        req_id: &str,
    ) -> bool {
        self.resolved_requests.contains(&(
            hub_id.to_owned(),
            session_id.map(str::to_owned),
            kind,
            req_id.to_owned(),
        ))
    }
}
