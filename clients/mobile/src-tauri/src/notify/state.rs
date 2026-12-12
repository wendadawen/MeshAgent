//! 单个 Hub 的通知状态机：维护会话真实归属、标题缓存、补齐抑制窗口与有界事件去重。

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;

use mesh_protocol::{Event, Session, SessionStatus};

use super::{NotificationPayload, NotifyKind, NotifyPrefs, NotifyTarget};

const MAX_SESSION_CACHE: usize = 512;
const MAX_DEDUP_KEYS: usize = 512;

type RequestKey = (Option<String>, String);
type TurnKey = (Option<String>, String);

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

#[derive(Debug, Clone, Default)]
struct SessionMeta {
    title: Option<String>,
    /// 真实父会话归属：仅来自协议 `Session.parent_id`，绝不根据标题或正文猜测。
    parent_id: Option<String>,
    status: SessionStatus,
    archived: bool,
    /// 仅来自 `Event::QueueUpdated`，标记该会话是否存在待发出队列项。
    has_queued: bool,
    /// 最近一次已知权威序号，防止 `Reply::Events` 中较旧的 `SessionUpdated` 倒灌覆盖新状态。
    last_seq: u64,
    touched: u64,
}

fn is_busy(status: SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::Running | SessionStatus::WaitingApproval
    )
}

#[derive(Debug, Clone, Copy)]
struct PendingCatchup {
    is_question: bool,
    deferred: bool,
}

#[derive(Default)]
pub(super) struct HubNotifyState {
    sessions: HashMap<String, SessionMeta>,
    touch_clock: u64,
    pub(super) last_seen_seq: u64,
    /// 断线重连进入补齐窗口时记录 `latest_seq`，抑制历史补齐风暴并仅对未结审批/提问做单条汇总。
    pub(super) catchup_until: Option<u64>,
    /// 补齐窗口内仍处于挂起态的真人审批/提问（保留真实类型与是否异步）。
    catchup_pending: HashMap<RequestKey, PendingCatchup>,
    /// 补齐窗口内见到过的异步提问键，用于子会话异步提问上报给人时保留异步属性。
    catchup_deferred: HashSet<RequestKey>,
    /// 已处理或已提醒的轮次键 `(session_id, turn_id)`，防止同轮次重复弹出。
    handled_turns: BoundedKeySet<TurnKey>,
    /// 已向用户提醒过的审批/提问键 `(session_id, request_id)`，防止同请求或上报事件重复弹出。
    notified_requests: BoundedKeySet<RequestKey>,
    /// 已收到解决事件的审批/提问键 `(session_id, request_id)`，防止已解决请求滞后或重放再弹窗。
    resolved_requests: BoundedKeySet<RequestKey>,
}

impl HubNotifyState {
    pub(super) fn on_connected(&mut self, latest_seq: u64) {
        if self.last_seen_seq > latest_seq {
            *self = Self::default();
        }
        if latest_seq > 0 && self.last_seen_seq < latest_seq {
            self.catchup_until = Some(latest_seq);
        } else if self.catchup_pending.is_empty() {
            self.catchup_until = None;
            self.catchup_deferred.clear();
        }
    }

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

    pub(super) fn record_session(&mut self, session: &Session, seq: Option<u64>) {
        let sid = session.id.trim();
        if sid.is_empty() {
            return;
        }
        if let Some(ev_seq) = seq
            && let Some(existing) = self.sessions.get(sid)
            && ev_seq < existing.last_seq
        {
            return;
        }
        let parent_id = session
            .parent_id
            .as_deref()
            .map(str::trim)
            .filter(|parent| !parent.is_empty())
            .map(str::to_owned);
        let next_title = (!session.title.trim().is_empty()).then(|| session.title.clone());
        let touched = self.next_touch();
        let meta_seq = seq.unwrap_or(self.last_seen_seq);

        if let Some(existing) = self.sessions.get_mut(sid) {
            if let Some(title) = next_title {
                existing.title = Some(title);
            }
            existing.parent_id = parent_id;
            existing.status = session.status;
            existing.archived = session.archived;
            if session.archived {
                existing.has_queued = false;
            }
            existing.last_seq = existing.last_seq.max(meta_seq);
            existing.touched = touched;
            return;
        }

        self.evict_sessions_if_full();
        self.sessions.insert(
            sid.to_owned(),
            SessionMeta {
                title: next_title,
                parent_id,
                status: session.status,
                archived: session.archived,
                has_queued: false,
                last_seq: meta_seq,
                touched,
            },
        );
    }

    fn record_queue(&mut self, session_id: Option<&str>, has_queued: bool) {
        let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        let touched = self.next_touch();
        if let Some(existing) = self.sessions.get_mut(sid) {
            existing.has_queued = has_queued;
            existing.touched = touched;
            return;
        }
        if !has_queued {
            return;
        }
        self.evict_sessions_if_full();
        self.sessions.insert(
            sid.to_owned(),
            SessionMeta {
                has_queued: true,
                touched,
                ..SessionMeta::default()
            },
        );
    }

    fn is_known_child(&self, session_id: Option<&str>) -> bool {
        session_id
            .map(str::trim)
            .and_then(|sid| self.sessions.get(sid))
            .is_some_and(|meta| meta.parent_id.is_some())
    }

    fn has_pending_followup(&self, session_id: Option<&str>) -> bool {
        let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        self.sessions.get(sid).is_some_and(|meta| meta.has_queued)
            || self.sessions.values().any(|meta| {
                !meta.archived && meta.parent_id.as_deref() == Some(sid) && is_busy(meta.status)
            })
    }

    fn title_for(&self, session_id: Option<&str>) -> String {
        session_id
            .map(str::trim)
            .and_then(|sid| self.sessions.get(sid))
            .and_then(|meta| meta.title.as_deref())
            .filter(|title| !title.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "MeshAgent".to_owned())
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
        self.catchup_pending.retain(|(sid, id), _| {
            id != clean || (session_id.is_some() && sid.as_deref() != session_id)
        });
        self.catchup_deferred.retain(|(sid, id)| {
            id != clean || (session_id.is_some() && sid.as_deref() != session_id)
        });
    }

    pub(super) fn track_catchup_event(&mut self, session_id: Option<&str>, event: &Event) {
        let sid = session_id.map(str::to_owned);
        match event {
            Event::ApprovalRequested { request } => {
                let id = request.id.trim();
                if !id.is_empty()
                    && !self.is_request_resolved(session_id, id)
                    && !self.is_request_notified(session_id, id)
                {
                    self.catchup_pending.insert(
                        (sid, id.to_owned()),
                        PendingCatchup {
                            is_question: false,
                            deferred: false,
                        },
                    );
                }
            }
            Event::ApprovalResolved { approval_id, .. } => {
                self.mark_request_resolved(session_id, approval_id);
            }
            Event::QuestionRequested { request } => {
                let id = request.id.trim();
                if !id.is_empty() {
                    let key = (sid, id.to_owned());
                    if request.deferred {
                        self.catchup_deferred.insert(key.clone());
                    }
                    if !request.awaiting_parent
                        && !self.is_request_resolved(session_id, id)
                        && !self.is_request_notified(session_id, id)
                    {
                        self.catchup_pending.insert(
                            key,
                            PendingCatchup {
                                is_question: true,
                                deferred: request.deferred,
                            },
                        );
                    }
                }
            }
            Event::QuestionResolved { question_id, .. } => {
                self.mark_request_resolved(session_id, question_id);
            }
            Event::RequestEscalated {
                request_id,
                is_question,
            } => {
                let id = request_id.trim();
                if !id.is_empty()
                    && !self.is_request_resolved(session_id, id)
                    && !self.is_request_notified(session_id, id)
                {
                    let key = (sid, id.to_owned());
                    let deferred = self.catchup_deferred.contains(&key);
                    self.catchup_pending.insert(
                        key,
                        PendingCatchup {
                            is_question: *is_question,
                            deferred,
                        },
                    );
                }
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
                    let keep_deferred = *ok && !*interrupted;
                    self.catchup_pending.retain(|(s, _), pending| {
                        s.as_deref() != Some(target) || (keep_deferred && pending.deferred)
                    });
                    if !keep_deferred {
                        self.catchup_deferred
                            .retain(|(s, _)| s.as_deref() != Some(target));
                    }
                }
            }
            Event::QueueUpdated { queue } => {
                self.record_queue(session_id, !queue.is_empty());
            }
            Event::SessionCleared => {
                if let Some(target) = session_id {
                    self.catchup_pending
                        .retain(|(s, _), _| s.as_deref() != Some(target));
                    self.catchup_deferred
                        .retain(|(s, _)| s.as_deref() != Some(target));
                }
            }
            _ => {}
        }
    }

    pub(super) fn finish_catchup(
        &mut self,
        hub_id: &str,
        prefs: NotifyPrefs,
    ) -> Option<NotificationPayload> {
        self.catchup_until = None;
        self.catchup_deferred.clear();
        let pending = std::mem::take(&mut self.catchup_pending);
        let unresolved = pending.len();
        if unresolved == 0 || !prefs.approval {
            return None;
        }
        let target = if unresolved == 1 {
            let ((sid, req_id), item) = pending.iter().next()?;
            let kind = if item.is_question {
                NotifyKind::Question
            } else {
                NotifyKind::Approval
            };
            NotifyTarget::new(hub_id, sid.as_deref(), kind, None, Some(req_id))
        } else {
            let kind = if pending.values().all(|item| item.is_question) {
                NotifyKind::Question
            } else {
                NotifyKind::Approval
            };
            NotifyTarget::hub_summary(hub_id, kind)
        };
        for (key, _) in pending {
            self.notified_requests.insert(key, MAX_DEDUP_KEYS);
        }
        let body = if unresolved == 1 {
            "有 1 条待处理的审批或提问".to_owned()
        } else {
            format!("有 {unresolved} 条待处理的审批或提问")
        };
        Some(NotificationPayload {
            title: "MeshAgent".to_owned(),
            body,
            target,
        })
    }

    pub(super) fn handle_live_event(
        &mut self,
        hub_id: &str,
        prefs: NotifyPrefs,
        session_id: Option<&str>,
        event: &Event,
    ) -> Option<NotificationPayload> {
        match event {
            Event::QueueUpdated { queue } => {
                self.record_queue(session_id, !queue.is_empty());
                None
            }
            Event::ApprovalResolved { approval_id, .. } => {
                self.mark_request_resolved(session_id, approval_id);
                None
            }
            Event::QuestionResolved { question_id, .. } => {
                self.mark_request_resolved(session_id, question_id);
                None
            }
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
                if *interrupted || self.is_known_child(session_id) {
                    return None;
                }
                let (kind, body) = if *ok {
                    if self.has_pending_followup(session_id) {
                        return None;
                    }
                    (NotifyKind::Done, prefs.done.then(|| "已完成".to_owned())?)
                } else {
                    if !prefs.failed {
                        return None;
                    }
                    let detail = error
                        .as_ref()
                        .map(|e| e.detail.trim())
                        .filter(|s| !s.is_empty());
                    let text = match detail {
                        Some(msg) => format!("出错：{msg}"),
                        None => "执行出错".to_owned(),
                    };
                    (NotifyKind::Failed, text)
                };
                Some(NotificationPayload {
                    title: self.title_for(session_id),
                    body,
                    target: NotifyTarget::new(hub_id, session_id, kind, Some(turn_id), None),
                })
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
                Some(NotificationPayload {
                    title: self.title_for(session_id),
                    body,
                    target: NotifyTarget::new(
                        hub_id,
                        session_id,
                        NotifyKind::Approval,
                        None,
                        Some(&request.id),
                    ),
                })
            }
            Event::QuestionRequested { request } => {
                if request.awaiting_parent
                    || !self.claim_human_request(prefs, session_id, &request.id)
                {
                    return None;
                }
                Some(NotificationPayload {
                    title: self.title_for(session_id),
                    body: "等待回答".to_owned(),
                    target: NotifyTarget::new(
                        hub_id,
                        session_id,
                        NotifyKind::Question,
                        None,
                        Some(&request.id),
                    ),
                })
            }
            Event::RequestEscalated {
                request_id,
                is_question,
            } => {
                if !self.claim_human_request(prefs, session_id, request_id) {
                    return None;
                }
                let (kind, body) = if *is_question {
                    (
                        NotifyKind::Question,
                        "子会话提问已上报，需人工回答".to_owned(),
                    )
                } else {
                    (
                        NotifyKind::Approval,
                        "子会话审批已上报，需人工处理".to_owned(),
                    )
                };
                Some(NotificationPayload {
                    title: self.title_for(session_id),
                    body,
                    target: NotifyTarget::new(hub_id, session_id, kind, None, Some(request_id)),
                })
            }
            _ => None,
        }
    }
}

pub(super) fn effective_session_id<'a>(
    envelope_sid: Option<&'a str>,
    event: &'a Event,
) -> Option<&'a str> {
    envelope_sid
        .filter(|sid| !sid.trim().is_empty())
        .or_else(|| match event {
            Event::ApprovalRequested { request } if !request.session_id.trim().is_empty() => {
                Some(request.session_id.as_str())
            }
            Event::QuestionRequested { request } if !request.session_id.trim().is_empty() => {
                Some(request.session_id.as_str())
            }
            Event::SessionUpdated { session } if !session.id.trim().is_empty() => {
                Some(session.id.as_str())
            }
            _ => None,
        })
}
