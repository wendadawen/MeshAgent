//! 单个 Hub 的通知状态机：维护会话归属、去重、未决异步提问水位与实时事件决策。

use std::collections::{HashSet, VecDeque};

use mesh_protocol::{ErrorCode, Event, QuestionRequest, Reply};

use crate::traits::ConnectionVia;

use super::session_cache::{BoundedKeyMap, BoundedKeySet, SessionCache};
use super::target::SentTargetRing;
use super::{NotificationPayload, NotifyPrefs, NotifyTarget, NotifyTargetKind};

pub(super) const MAX_DEDUP_KEYS: usize = 512;

pub(super) type RequestKey = (Option<String>, String);

/// `on_connected` 同步游标时的连接态迁移类型，用于区分清库倒退与同库正向跳号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConnectedTransition {
    /// 同库无新跳号（如稳态心跳刷新）。
    Steady,
    /// 同库正向跳号（开启或推进补齐窗口）。
    Jumped,
    /// 清库重建（序号倒退，已复位该 Hub 全部通知状态）。
    Reset,
}

pub(super) fn request_key(session_id: Option<&str>, id: &str) -> RequestKey {
    (session_id.map(str::to_owned), id.to_owned())
}

pub(super) fn is_key_live(
    live_keys: &HashSet<RequestKey>,
    session_id: Option<&str>,
    request_id: &str,
) -> bool {
    live_keys.contains(&request_key(session_id, request_id))
        || (session_id.is_none() && live_keys.iter().any(|(_, id)| id == request_id))
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PendingCatchup {
    pub(super) seq: u64,
    pub(super) is_question: bool,
    pub(super) deferred: bool,
}

#[derive(Default)]
pub(super) struct HubNotifyState {
    pub(super) sessions: SessionCache,
    pub(super) last_seen_seq: u64,
    /// 断线重连进入补齐窗口时记录 `latest_seq`，抑制历史补齐风暴并仅对未结审批/提问做单条汇总。
    pub(super) catchup_until: Option<u64>,
    /// 补齐窗口内仍处于挂起态的真人审批/提问（保留真实类型、序号与是否异步）。
    pub(super) catchup_pending: VecDeque<(RequestKey, PendingCatchup)>,
    /// 补齐窗口内见到过的异步提问键，用于子会话异步提问上报给人时保留异步属性。
    pub(super) catchup_deferred: VecDeque<RequestKey>,
    /// 已处理或已提醒的轮次键 `(session_id, turn_id)`，防止同轮次重复弹出。
    pub(super) handled_turns: BoundedKeySet<RequestKey>,
    /// 已向用户提醒过的审批/提问键 `(session_id, request_id) -> 首次/最新观测序号`，
    /// 既用于防重复弹窗，也在异步待决对账时保护快照后新到达的实时请求。
    pub(super) notified_requests: BoundedKeyMap<RequestKey, u64>,
    /// 已收到解决事件的审批/提问键 `(session_id, request_id)`，防止已解决请求滞后或重放再弹窗。
    pub(super) resolved_requests: BoundedKeySet<RequestKey>,
    /// 最近一次 `ListPending` 快照对账的权威水位，保护高水位通知不被补齐期旧宽泛事件反杀。
    pub(super) reconciled_seq: u64,
    /// 当前未决的异步提问键 `(session_id, question_id) -> 观测序号`，
    /// 用于抑制紧随其后的 `Done` 通知覆写提问提醒，并在异步对账时保留快照后新到的实时提问。
    pub(super) active_deferred_questions: BoundedKeyMap<RequestKey, u64>,
    /// 最近一次在线连接使用的链路类型与传输代际，用于识别在线态 Relay↔LAN 无感热切链。
    pub(super) last_via: Option<ConnectionVia>,
    pub(super) last_conn_gen: u64,
}

impl HubNotifyState {
    /// 同步连接就绪序号，明确区分稳态、同库正向跳号与清库倒退三种迁移。
    pub(super) fn on_connected(&mut self, latest_seq: u64) -> ConnectedTransition {
        let reset = self.last_seen_seq > latest_seq || self.reconciled_seq > latest_seq;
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
        if reset {
            ConnectedTransition::Reset
        } else if jumped && prev_catchup != Some(latest_seq) {
            ConnectedTransition::Jumped
        } else {
            ConnectedTransition::Steady
        }
    }

    /// 结合在线态、链路类型与连接代际同步游标：在线态 Relay↔LAN 无感热切链不新开 `catchup_until` 抑制窗口。
    pub(super) fn on_connected_state(
        &mut self,
        latest_seq: u64,
        via: ConnectionVia,
        conn_gen: u64,
        was_online: bool,
    ) -> ConnectedTransition {
        let reset = self.last_seen_seq > latest_seq || self.reconciled_seq > latest_seq;
        if reset {
            *self = Self::default();
            self.last_via = Some(via);
            self.last_conn_gen = conn_gen;
            if latest_seq > 0 {
                self.catchup_until = Some(latest_seq);
            }
            return ConnectedTransition::Reset;
        }
        let hot_cutover = was_online && self.last_via.is_some_and(|prev| prev != via);
        self.last_via = Some(via);
        self.last_conn_gen = conn_gen;
        let prev_catchup = self.catchup_until;
        let jumped = latest_seq > 0 && self.last_seen_seq < latest_seq;
        if hot_cutover {
            if let Some(existing) = self.catchup_until {
                self.catchup_until = Some(existing.max(latest_seq));
            }
            return if jumped {
                ConnectedTransition::Jumped
            } else {
                ConnectedTransition::Steady
            };
        }
        if jumped {
            self.catchup_until = Some(latest_seq);
        } else if self.catchup_pending.is_empty() {
            self.catchup_until = None;
            self.catchup_deferred.clear();
        }
        if jumped && prev_catchup != Some(latest_seq) {
            ConnectedTransition::Jumped
        } else {
            ConnectedTransition::Steady
        }
    }

    pub(super) fn on_disconnected(&mut self) {
        self.last_via = None;
        self.last_conn_gen = 0;
    }

    pub(super) fn observe_reply(&mut self, reply: &Reply) {
        match reply {
            Reply::Sessions { sessions } => {
                for session in sessions {
                    self.sessions.record_session(session, None);
                }
            }
            Reply::Session(session) => self.sessions.record_session(session, None),
            Reply::CollabSnapshot { collab } => {
                for child in collab {
                    self.sessions.record_collab_child(None, child, None);
                }
            }
            Reply::SessionDetail {
                session,
                queue,
                queue_held,
                pending_questions,
                stats,
                events,
                collab,
                ..
            } => {
                // 队列和父会话可用详情游标；子会话有独立事件流，不能冒用父会话水位。
                let seq = stats
                    .as_ref()
                    .map(|s| s.as_of_seq)
                    .or_else(|| events.last().map(|e| e.seq));
                self.sessions.record_session(session, seq);
                self.sessions.record_queue(
                    Some(&session.id),
                    !session.archived && !queue.is_empty() && !*queue_held,
                    !session.archived && *queue_held,
                    seq,
                );
                self.record_session_deferred(&session.id, pending_questions, seq.unwrap_or(0));
                for child in collab {
                    self.sessions
                        .record_collab_child(Some(&session.id), child, seq);
                }
            }
            _ => {}
        }
    }

    pub(super) fn on_stream_resync(&mut self, latest_seq: u64) -> bool {
        let reset = self.last_seen_seq > latest_seq || self.reconciled_seq > latest_seq;
        if reset {
            *self = Self::default();
        } else {
            self.sessions.reset_volatile_state();
        }
        self.last_seen_seq = latest_seq;
        self.catchup_until = None;
        self.clear_catchup_pending();
        reset
    }

    pub(super) fn has_any_active_deferred_questions(&self) -> bool {
        self.active_deferred_questions.iter().next().is_some()
    }

    /// 返回发起 `ListPending` 对账前该 Hub 已知的权威水位（严格区分在途快照之前/之后的实时请求）。
    pub(super) fn reconcile_watermark(&self) -> u64 {
        self.last_seen_seq
            .max(self.catchup_until.unwrap_or(0))
            .max(self.reconciled_seq)
    }

    pub(super) fn is_request_resolved(&self, session_id: Option<&str>, request_id: &str) -> bool {
        let clean = request_id.trim();
        !clean.is_empty()
            && (self
                .resolved_requests
                .contains(&request_key(session_id, clean))
                || self.resolved_requests.contains(&request_key(None, clean)))
    }

    pub(super) fn is_request_notified(&self, session_id: Option<&str>, request_id: &str) -> bool {
        let clean = request_id.trim();
        !clean.is_empty()
            && self
                .notified_requests
                .contains_key(&request_key(session_id, clean))
    }

    fn claim_human_request(
        &mut self,
        prefs: NotifyPrefs,
        seq: u64,
        session_id: Option<&str>,
        request_id: &str,
    ) -> bool {
        let clean = request_id.trim();
        if self.is_request_resolved(session_id, clean)
            || (!clean.is_empty()
                && !self.notified_requests.insert_new(
                    request_key(session_id, clean),
                    seq,
                    MAX_DEDUP_KEYS,
                ))
        {
            return false;
        }
        prefs.approval
    }

    pub(super) fn mark_request_resolved(&mut self, session_id: Option<&str>, request_id: &str) {
        let clean = request_id.trim();
        if clean.is_empty() {
            return;
        }
        self.resolved_requests
            .insert(request_key(session_id, clean), MAX_DEDUP_KEYS);
        let keep = |(sid, id): &RequestKey| {
            id != clean || (session_id.is_some() && sid.as_deref() != session_id)
        };
        self.catchup_pending.retain(|(k, _)| keep(k));
        self.catchup_deferred.retain(keep);
        self.active_deferred_questions.retain(|k, _| keep(k));
    }

    fn track_deferred_question(&mut self, seq: u64, session_id: Option<&str>, raw_id: &str) {
        let clean = raw_id.trim();
        if !clean.is_empty() && !self.is_request_resolved(session_id, clean) {
            self.active_deferred_questions.upsert_max(
                request_key(session_id, clean),
                seq,
                MAX_DEDUP_KEYS,
            );
        }
    }

    /// 仅删除不晚于 `up_to_seq` 的异步提问记录，防止补齐期历史帧误杀高水位 `ListPending` 写入的新提问。
    pub(super) fn drop_session_deferred(&mut self, target: &str, up_to_seq: u64) {
        self.active_deferred_questions
            .retain(|(sid, _), &seen_seq| sid.as_deref() != Some(target) || seen_seq > up_to_seq);
    }

    pub(super) fn record_session_deferred(
        &mut self,
        session_id: &str,
        questions: &[QuestionRequest],
        seq: u64,
    ) {
        let sid = session_id.trim();
        if sid.is_empty() {
            return;
        }
        // 保留晚于本次详情快照的新实时异步提问，仅刷新不晚于快照水位的旧记录。
        self.active_deferred_questions
            .retain(|(existing_sid, _), &seen_seq| {
                existing_sid.as_deref() != Some(sid) || seen_seq > seq
            });
        for q in questions.iter().filter(|q| q.deferred) {
            self.track_deferred_question(seq, Some(sid), &q.id);
        }
    }

    fn has_active_deferred_question(&self, session_id: Option<&str>) -> bool {
        session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|sid| {
                self.active_deferred_questions
                    .iter()
                    .any(|((existing_sid, _), _)| existing_sid.as_deref() == Some(sid))
            })
    }

    pub(super) fn is_pending_eligible(
        &self,
        session_id: Option<&str>,
        id: &str,
        check_archived: bool,
    ) -> bool {
        !id.is_empty()
            && !(check_archived && self.sessions.archived(session_id))
            && !self.is_request_resolved(session_id, id)
            && !self.is_request_notified(session_id, id)
    }

    /// 补齐与实时分支共享的前置状态维护：推进序号，并同步会话元数据、排队状态与请求解决标记。
    pub(super) fn apply_state_event(&mut self, seq: u64, session_id: Option<&str>, event: &Event) {
        self.last_seen_seq = seq;
        match event {
            Event::SessionUpdated { session } => {
                self.sessions.record_session(session, Some(seq));
                if session.archived {
                    self.drop_session_pending(session.id.trim(), false, seq);
                }
            }
            Event::QueueUpdated { queue, held } => self.sessions.record_queue(
                session_id,
                !queue.is_empty() && !*held,
                *held,
                Some(seq),
            ),
            Event::TurnStarted { turn_id, kind } => {
                self.sessions
                    .record_turn_started(session_id, turn_id, *kind);
            }
            Event::CollabTurnUpdated { turn } => {
                self.sessions.record_collab_turn(turn);
            }
            Event::ApprovalResolved { approval_id, .. } => {
                self.mark_request_resolved(session_id, approval_id);
            }
            Event::QuestionRequested { request } if request.deferred => {
                self.track_deferred_question(seq, session_id, &request.id);
            }
            Event::QuestionResolved { question_id, .. } => {
                self.mark_request_resolved(session_id, question_id);
            }
            Event::TurnFinished {
                ok, interrupted, ..
            } if !*ok || *interrupted => {
                if let Some(target) = session_id {
                    self.drop_session_deferred(target, seq);
                }
            }
            _ => {}
        }
    }

    pub(super) fn payload(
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
        seq: u64,
        session_id: Option<&str>,
        event: &Event,
    ) -> Option<NotificationPayload> {
        match event {
            Event::TurnFinished {
                turn_id,
                ok,
                interrupted,
                error,
                suppress_notify,
                ..
            } => {
                let finished_turn = self.sessions.take_finished_turn(session_id, turn_id);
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
                    if *suppress_notify
                        || self
                            .sessions
                            .has_pending_followup(session_id, finished_turn)
                        || self.has_active_deferred_question(session_id)
                    {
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
                    // 系统通知只显示与 Link 一致的短文案，不把原始诊断信息送到锁屏。
                    let text = format!("出错：{}", code.user_message());
                    (NotifyTargetKind::Failed, text)
                };
                Some(self.payload(hub_id, session_id, kind, body, Some(turn_id), None))
            }
            Event::ApprovalRequested { request } => {
                if !self.claim_human_request(prefs, seq, session_id, &request.id) {
                    return None;
                }
                Some(self.payload(
                    hub_id,
                    session_id,
                    NotifyTargetKind::Approval,
                    approval_body(request.tool_name.trim()),
                    None,
                    Some(&request.id),
                ))
            }
            Event::QuestionRequested { request } => {
                if request.awaiting_parent
                    || !self.claim_human_request(prefs, seq, session_id, &request.id)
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
                if !self.claim_human_request(prefs, seq, session_id, request_id) {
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

pub(super) fn approval_body(tool_name: &str) -> String {
    if tool_name.is_empty() {
        "等待审批".to_owned()
    } else {
        format!("等待审批：{tool_name}")
    }
}

pub(super) fn dismissals_in_ring(
    ring: &mut SentTargetRing,
    hub_id: &str,
    sid: Option<&str>,
    event: &Event,
    allow_broad_dismiss: bool,
) -> Vec<i32> {
    match event {
        Event::ApprovalResolved { approval_id, .. } => {
            ring.dismiss_request(hub_id, sid, approval_id)
        }
        Event::QuestionResolved { question_id, .. } => {
            ring.dismiss_request(hub_id, sid, question_id)
        }
        Event::SessionUpdated { session } if allow_broad_dismiss && session.archived => {
            ring.dismiss_session(hub_id, session.id.trim())
        }
        Event::SessionUpdated { session } if allow_broad_dismiss && !session.unread => {
            ring.dismiss_session_informational(hub_id, session.id.trim())
        }
        Event::TurnFinished {
            ok, interrupted, ..
        } if allow_broad_dismiss => sid
            .map(|session_id| {
                ring.dismiss_session_decisions(hub_id, session_id, !*ok || *interrupted)
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

pub(super) fn effective_session_id<'a>(
    envelope_sid: Option<&'a str>,
    event: &'a Event,
) -> Option<&'a str> {
    envelope_sid
        .map(str::trim)
        .filter(|sid| !sid.is_empty())
        .or_else(|| match event {
            Event::ApprovalRequested { request } => {
                let sid = request.session_id.trim();
                (!sid.is_empty()).then_some(sid)
            }
            Event::QuestionRequested { request } => {
                let sid = request.session_id.trim();
                (!sid.is_empty()).then_some(sid)
            }
            Event::SessionUpdated { session } => {
                let sid = session.id.trim();
                (!sid.is_empty()).then_some(sid)
            }
            _ => None,
        })
}
