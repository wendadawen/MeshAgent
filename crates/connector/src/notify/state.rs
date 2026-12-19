//! 单个 Hub 的通知状态机：维护会话真实归属、标题缓存、补齐抑制窗口与有界事件去重。

use std::collections::{HashSet, VecDeque};
use std::hash::Hash;

use super::session_cache::SessionCache;
use mesh_protocol::{ApprovalRequest, ErrorCode, Event, QuestionRequest};

use super::{NotificationPayload, NotifyPrefs, NotifyTarget, NotifyTargetKind};

const MAX_DEDUP_KEYS: usize = 512;

type RequestKey = (Option<String>, String);

/// 有界 FIFO 去重键集合：O(1) 判重、淘汰最旧键，避免无界增长或误删刚发生的事件键。
#[derive(Debug)]
struct BoundedKeySet<K> {
    set: HashSet<K>,
    order: VecDeque<K>,
}

impl<K> Default for BoundedKeySet<K> {
    fn default() -> Self {
        Self {
            set: HashSet::new(),
            order: VecDeque::new(),
        }
    }
}

impl<K: Eq + Hash + Clone> BoundedKeySet<K> {
    fn contains(&self, key: &K) -> bool {
        self.set.contains(key)
    }

    fn insert(&mut self, key: K, limit: usize) -> bool {
        if !self.set.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > limit {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingCatchup {
    is_question: bool,
    deferred: bool,
}

#[derive(Default)]
pub(super) struct HubNotifyState {
    pub(super) sessions: SessionCache,
    pub(super) last_seen_seq: u64,
    /// 断线重连进入补齐窗口时记录 `latest_seq`，抑制历史补齐风暴并仅对未结审批/提问做单条汇总。
    pub(super) catchup_until: Option<u64>,
    /// 补齐窗口内仍处于挂起态的真人审批/提问（保留真实类型与是否异步）。
    catchup_pending: VecDeque<(RequestKey, PendingCatchup)>,
    /// 补齐窗口内见到过的异步提问键，用于子会话异步提问上报给人时保留异步属性。
    catchup_deferred: VecDeque<RequestKey>,
    /// 已处理或已提醒的轮次键 `(session_id, turn_id)`，防止同轮次重复弹出。
    handled_turns: BoundedKeySet<RequestKey>,
    /// 已向用户提醒过的审批/提问键 `(session_id, request_id)`，防止同请求或上报事件重复弹出。
    notified_requests: BoundedKeySet<RequestKey>,
    /// 已收到解决事件的审批/提问键 `(session_id, request_id)`，防止已解决请求滞后或重放再弹窗。
    resolved_requests: BoundedKeySet<RequestKey>,
}

impl HubNotifyState {
    /// 同步连接就绪序号；若发生清库重置（序号倒退）或新的补齐跳号目标则返回 `true`。
    pub(super) fn on_connected(&mut self, latest_seq: u64) -> bool {
        let reset = self.last_seen_seq > latest_seq;
        if reset {
            *self = Self::default();
        }
        let prev_catchup = self.catchup_until;
        let jumped = latest_seq > 0 && self.last_seen_seq < latest_seq;
        if jumped {
            self.catchup_until = Some(latest_seq);
        } else if self.catchup_pending.is_empty() {
            self.catchup_until = None;
            self.catchup_deferred.clear();
        }
        reset || (jumped && prev_catchup != Some(latest_seq))
    }

    pub(super) fn is_request_resolved(&self, session_id: Option<&str>, request_id: &str) -> bool {
        let clean = request_id.trim();
        if clean.is_empty() {
            return false;
        }
        self.resolved_requests
            .contains(&(session_id.map(str::to_owned), clean.to_owned()))
            || self.resolved_requests.contains(&(None, clean.to_owned()))
    }

    fn is_request_notified(&self, session_id: Option<&str>, request_id: &str) -> bool {
        let clean = request_id.trim();
        if clean.is_empty() {
            return false;
        }
        self.notified_requests
            .contains(&(session_id.map(str::to_owned), clean.to_owned()))
    }

    fn claim_human_request(
        &mut self,
        prefs: NotifyPrefs,
        session_id: Option<&str>,
        request_id: &str,
    ) -> bool {
        let clean = request_id.trim();
        if self.is_request_resolved(session_id, clean) {
            return false;
        }
        if !clean.is_empty()
            && !self.notified_requests.insert(
                (session_id.map(str::to_owned), clean.to_owned()),
                MAX_DEDUP_KEYS,
            )
        {
            return false;
        }
        prefs.approval
    }

    fn mark_request_resolved(&mut self, session_id: Option<&str>, request_id: &str) {
        let clean = request_id.trim();
        if clean.is_empty() {
            return;
        }
        let key = (session_id.map(str::to_owned), clean.to_owned());
        self.resolved_requests.insert(key, MAX_DEDUP_KEYS);
        self.catchup_pending.retain(|((sid, id), _)| {
            id != clean || (session_id.is_some() && sid.as_deref() != session_id)
        });
        self.catchup_deferred.retain(|(sid, id)| {
            id != clean || (session_id.is_some() && sid.as_deref() != session_id)
        });
    }

    fn record_catchup_request(
        &mut self,
        session_id: Option<&str>,
        raw_id: &str,
        is_question: bool,
        deferred: bool,
    ) {
        let id = raw_id.trim();
        if id.is_empty()
            || self.is_request_resolved(session_id, id)
            || self.is_request_notified(session_id, id)
        {
            return;
        }
        let key = (session_id.map(str::to_owned), id.to_owned());
        if self.catchup_pending.iter().any(|(k, _)| k == &key) {
            return;
        }
        if self.catchup_pending.len() >= MAX_DEDUP_KEYS {
            self.catchup_pending.pop_front();
        }
        self.catchup_pending.push_back((
            key,
            PendingCatchup {
                is_question,
                deferred,
            },
        ));
    }

    /// 补齐与实时分支共享的前置状态维护：推进序号，并同步会话元数据、排队状态与请求解决标记。
    pub(super) fn apply_state_event(&mut self, seq: u64, session_id: Option<&str>, event: &Event) {
        self.last_seen_seq = seq;
        match event {
            Event::SessionUpdated { session } => {
                self.sessions.record_session(session, Some(seq));
                if session.archived {
                    self.drop_session_pending(&session.id, false);
                }
            }
            Event::QueueUpdated { queue } => {
                self.sessions
                    .record_queue(session_id, !queue.is_empty(), Some(seq))
            }
            Event::ApprovalResolved { approval_id, .. } => {
                self.mark_request_resolved(session_id, approval_id);
            }
            Event::QuestionResolved { question_id, .. } => {
                self.mark_request_resolved(session_id, question_id);
            }
            _ => {}
        }
    }

    pub(super) fn track_catchup_event(&mut self, session_id: Option<&str>, event: &Event) {
        let sid = session_id.map(str::to_owned);
        match event {
            Event::ApprovalRequested { request } => {
                self.record_catchup_request(session_id, &request.id, false, false);
            }
            Event::QuestionRequested { request } => {
                let id = request.id.trim();
                if !id.is_empty() && request.deferred {
                    let key = (sid, id.to_owned());
                    if !self.catchup_deferred.contains(&key) {
                        if self.catchup_deferred.len() >= MAX_DEDUP_KEYS {
                            self.catchup_deferred.pop_front();
                        }
                        self.catchup_deferred.push_back(key);
                    }
                }
                if !request.awaiting_parent {
                    self.record_catchup_request(session_id, id, true, request.deferred);
                }
            }
            Event::RequestEscalated { request_id } => {
                let id = request_id.trim();
                let deferred =
                    !id.is_empty() && self.catchup_deferred.contains(&(sid, id.to_owned()));
                self.record_catchup_request(session_id, id, true, deferred);
            }
            Event::TurnFinished {
                turn_id,
                ok,
                interrupted,
                ..
            } => {
                let clean_turn = turn_id.trim();
                if !clean_turn.is_empty() {
                    self.handled_turns
                        .insert((sid, clean_turn.to_owned()), MAX_DEDUP_KEYS);
                }
                if let Some(target) = session_id {
                    self.drop_session_pending(target, *ok && !*interrupted);
                }
            }
            _ => {}
        }
    }

    fn drop_session_pending(&mut self, target: &str, keep_deferred: bool) {
        self.catchup_pending.retain(|((sid, _), item)| {
            sid.as_deref() != Some(target) || (keep_deferred && item.deferred)
        });
        if !keep_deferred {
            self.catchup_deferred
                .retain(|(sid, _)| sid.as_deref() != Some(target));
        }
    }

    pub(super) fn clear_catchup_pending(&mut self) {
        self.catchup_pending.clear();
        self.catchup_deferred.clear();
    }

    pub(super) fn finish_catchup(
        &mut self,
        hub_id: &str,
        prefs: NotifyPrefs,
    ) -> Option<NotificationPayload> {
        self.catchup_until = None;
        self.catchup_deferred.clear();
        self.drain_summary(hub_id, prefs)
    }

    /// 用 `ListPending` 快照对账未决审批与提问：
    /// 仅剩 1 条有效待决时保留真实 `tool_name` 与会话标题，多条时聚合为单条 Hub 摘要。
    /// 不清空 `catchup_until`，以便 `Lagged` 补齐流尚未追至目标序号前继续抑制历史通知风暴。
    pub(super) fn reconcile_pending(
        &mut self,
        hub_id: &str,
        prefs: NotifyPrefs,
        approvals: &[ApprovalRequest],
        questions: &[QuestionRequest],
    ) -> Option<NotificationPayload> {
        self.clear_catchup_pending();
        if !prefs.approval {
            return None;
        }
        enum ActivePending<'a> {
            Approval {
                sid: Option<&'a str>,
                id: &'a str,
                tool_name: &'a str,
            },
            Question {
                sid: Option<&'a str>,
                id: &'a str,
            },
        }
        let mut seen: HashSet<RequestKey> = HashSet::new();
        let mut active: Vec<(RequestKey, ActivePending<'_>)> = Vec::new();
        for req in approvals {
            let id = req.id.trim();
            let sid = (!req.session_id.trim().is_empty()).then_some(req.session_id.as_str());
            if id.is_empty()
                || self.sessions.archived(sid)
                || self.is_request_resolved(sid, id)
                || self.is_request_notified(sid, id)
            {
                continue;
            }
            let key = (sid.map(str::to_owned), id.to_owned());
            if seen.insert(key.clone()) {
                active.push((
                    key,
                    ActivePending::Approval {
                        sid,
                        id,
                        tool_name: req.tool_name.trim(),
                    },
                ));
            }
        }
        for req in questions {
            let id = req.id.trim();
            let sid = (!req.session_id.trim().is_empty()).then_some(req.session_id.as_str());
            if req.awaiting_parent
                || id.is_empty()
                || self.sessions.archived(sid)
                || self.is_request_resolved(sid, id)
                || self.is_request_notified(sid, id)
            {
                continue;
            }
            let key = (sid.map(str::to_owned), id.to_owned());
            if seen.insert(key.clone()) {
                active.push((key, ActivePending::Question { sid, id }));
            }
        }
        if active.is_empty() {
            return None;
        }
        if active.len() == 1 {
            let (key, item) = active.pop()?;
            self.notified_requests.insert(key, MAX_DEDUP_KEYS);
            return match item {
                ActivePending::Approval { sid, id, tool_name } => {
                    let body = if tool_name.is_empty() {
                        "等待审批".to_owned()
                    } else {
                        format!("等待审批：{tool_name}")
                    };
                    Some(self.payload(
                        hub_id,
                        sid,
                        NotifyTargetKind::Approval,
                        body,
                        None,
                        Some(id),
                    ))
                }
                ActivePending::Question { sid, id } => Some(self.payload(
                    hub_id,
                    sid,
                    NotifyTargetKind::Question,
                    "等待回答".to_owned(),
                    None,
                    Some(id),
                )),
            };
        }
        let all_questions = active
            .iter()
            .all(|(_, item)| matches!(item, ActivePending::Question { .. }));
        let unresolved = active.len();
        for (key, _) in active {
            self.notified_requests.insert(key, MAX_DEDUP_KEYS);
        }
        let kind = if all_questions {
            NotifyTargetKind::Question
        } else {
            NotifyTargetKind::Approval
        };
        Some(NotificationPayload {
            title: "MeshAgent".to_owned(),
            body: format!("有 {unresolved} 条待处理的审批或提问"),
            target: NotifyTarget::hub_summary(hub_id, kind),
        })
    }

    pub(super) fn drain_summary(
        &mut self,
        hub_id: &str,
        prefs: NotifyPrefs,
    ) -> Option<NotificationPayload> {
        let mut pending = std::mem::take(&mut self.catchup_pending);
        pending.retain(|((sid, _), _)| !self.sessions.archived(sid.as_deref()));
        let unresolved = pending.len();
        if unresolved == 0 || !prefs.approval {
            return None;
        }
        let target = if unresolved == 1 {
            let ((sid, req_id), item) = pending.front()?;
            let kind = if item.is_question {
                NotifyTargetKind::Question
            } else {
                NotifyTargetKind::Approval
            };
            NotifyTarget::new(hub_id, sid.as_deref(), kind, None, Some(req_id))
        } else {
            let kind = if pending.iter().all(|(_, item)| item.is_question) {
                NotifyTargetKind::Question
            } else {
                NotifyTargetKind::Approval
            };
            NotifyTarget::hub_summary(hub_id, kind)
        };
        for (key, _) in pending {
            self.notified_requests.insert(key, MAX_DEDUP_KEYS);
        }
        let body = format!("有 {unresolved} 条待处理的审批或提问");
        Some(NotificationPayload {
            title: "MeshAgent".to_owned(),
            body,
            target,
        })
    }

    fn payload(
        &self,
        hub_id: &str,
        session_id: Option<&str>,
        kind: NotifyTargetKind,
        body: String,
        turn_id: Option<&str>,
        request_id: Option<&str>,
    ) -> NotificationPayload {
        NotificationPayload {
            title: self.sessions.title_for(session_id),
            body,
            target: NotifyTarget::new(hub_id, session_id, kind, turn_id, request_id),
        }
    }

    pub(super) fn handle_live_event(
        &mut self,
        hub_id: &str,
        prefs: NotifyPrefs,
        session_id: Option<&str>,
        event: &Event,
    ) -> Option<NotificationPayload> {
        match event {
            Event::TurnFinished {
                turn_id,
                ok,
                interrupted,
                error,
                ..
            } => {
                let clean_turn = turn_id.trim();
                if !clean_turn.is_empty()
                    && !self.handled_turns.insert(
                        (session_id.map(str::to_owned), clean_turn.to_owned()),
                        MAX_DEDUP_KEYS,
                    )
                {
                    return None;
                }
                if *interrupted || self.sessions.is_known_child(session_id) {
                    return None;
                }
                let (kind, body) = if *ok {
                    if self.sessions.has_pending_followup(session_id) {
                        return None;
                    }
                    (
                        NotifyTargetKind::Done,
                        prefs.done.then(|| "已完成".to_owned())?,
                    )
                } else {
                    if !prefs.failed {
                        return None;
                    }
                    let code = error.as_ref().map_or(ErrorCode::TurnFailed, |e| e.code);
                    let text = format!("出错：{}", super::error_text(code));
                    (NotifyTargetKind::Failed, text)
                };
                Some(self.payload(hub_id, session_id, kind, body, Some(turn_id), None))
            }
            Event::ApprovalRequested { request } => {
                if !self.claim_human_request(prefs, session_id, &request.id) {
                    return None;
                }
                let tool = request.tool_name.trim();
                let body = if tool.is_empty() {
                    "等待审批".to_owned()
                } else {
                    format!("等待审批：{tool}")
                };
                Some(self.payload(
                    hub_id,
                    session_id,
                    NotifyTargetKind::Approval,
                    body,
                    None,
                    Some(&request.id),
                ))
            }
            Event::QuestionRequested { request } => {
                if request.awaiting_parent
                    || !self.claim_human_request(prefs, session_id, &request.id)
                {
                    return None;
                }
                Some(self.payload(
                    hub_id,
                    session_id,
                    NotifyTargetKind::Question,
                    "等待回答".to_owned(),
                    None,
                    Some(&request.id),
                ))
            }
            Event::RequestEscalated { request_id } => {
                if !self.claim_human_request(prefs, session_id, request_id) {
                    return None;
                }
                Some(self.payload(
                    hub_id,
                    session_id,
                    NotifyTargetKind::Question,
                    "子会话提问已上报，需人工回答".to_owned(),
                    None,
                    Some(request_id),
                ))
            }
            _ => None,
        }
    }
}
