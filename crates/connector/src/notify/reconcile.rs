//! 单个 Hub 的补齐窗口汇总与 `ListPending` 异步对账逻辑。

use std::collections::{HashMap, HashSet};

use mesh_protocol::{ApprovalRequest, Event, QuestionRequest};

use super::dismiss::approval_body;
use super::state::{HubNotifyState, MAX_DEDUP_KEYS, PendingCatchup, RequestKey, is_key_live};
use super::{BuiltNotice, NotificationPayload, NotifyPrefs, NotifyTarget, NotifyTargetKind};

impl HubNotifyState {
    fn record_catchup_request(
        &mut self,
        seq: u64,
        session_id: Option<&str>,
        raw_id: &str,
        is_question: bool,
        deferred: bool,
    ) {
        let id = raw_id.trim();
        if !self.is_pending_eligible(session_id, id, false) {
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
                seq,
                is_question,
                deferred,
            },
        ));
    }

    pub(super) fn track_catchup_event(
        &mut self,
        seq: u64,
        session_id: Option<&str>,
        event: &Event,
    ) {
        if self.sessions.archived(session_id) {
            return;
        }
        let sid = session_id.map(str::to_owned);
        match event {
            Event::ApprovalRequested { request } => {
                // 已由 ListPending 在 reconciled_seq 对账过的历史请求绝不重放为补齐幽灵通知。
                if seq > self.reconciled_seq {
                    self.record_catchup_request(seq, session_id, &request.id, false, false);
                }
            }
            Event::QuestionRequested { request } => {
                if seq <= self.reconciled_seq {
                    return;
                }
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
                    self.record_catchup_request(seq, session_id, id, true, request.deferred);
                }
            }
            Event::RequestEscalated { request_id } => {
                if seq <= self.reconciled_seq {
                    return;
                }
                let id = request_id.trim();
                let key = (sid, id.to_owned());
                let deferred = !id.is_empty()
                    && (self.catchup_deferred.contains(&key)
                        || self.active_deferred_questions.contains_key(&key)
                        || self.hidden_deferred_questions.contains(&key));
                self.record_catchup_request(seq, session_id, id, true, deferred);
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
                    self.drop_session_pending(target, *ok && !*interrupted, seq);
                }
            }
            _ => {}
        }
    }

    pub(super) fn drop_session_pending(
        &mut self,
        target: &str,
        keep_deferred: bool,
        up_to_seq: u64,
    ) {
        let keep = |((sid, _), item): &(RequestKey, PendingCatchup)| {
            sid.as_deref() != Some(target)
                || item.seq > up_to_seq
                || (keep_deferred && item.deferred)
        };
        self.catchup_pending.retain(keep);
        self.resync_backup_pending.retain(keep);
        if !keep_deferred {
            self.catchup_deferred
                .retain(|(sid, _)| sid.as_deref() != Some(target));
            self.drop_session_deferred(target, up_to_seq);
        }
    }

    pub(super) fn clear_catchup_pending(&mut self) {
        self.catchup_pending.clear();
        self.resync_backup_pending.clear();
        self.catchup_deferred.clear();
    }

    pub(super) fn finish_catchup(
        &mut self,
        hub_id: &str,
        prefs: NotifyPrefs,
    ) -> Option<BuiltNotice> {
        self.catchup_until = None;
        self.catchup_deferred.clear();
        self.drain_summary(hub_id, prefs)
    }

    /// 用 `ListPending` 快照对账未决审批与提问：
    /// - 写 `active_deferred_questions` 与 `live_keys` 前严格校验 `!is_request_resolved`，防止过期快照复活已解决提问；
    /// - 以 `cutoff`（发起快照时的权威水位）保护在途快照之后新到达的实时审批/提问（`seq > cutoff`），绝不误清或误撤；
    /// - 将 `reconciled_seq` 与快照发现的新异步提问水位提升至 `cutoff.max(completed_seq)`，防止 `biased` 抢跑反杀；
    /// - 不清空 `catchup_until`，以便 `Lagged` 补齐流尚未追至目标序号前继续抑制历史通知风暴。
    pub(super) fn reconcile_pending(
        &mut self,
        hub_id: &str,
        prefs: NotifyPrefs,
        snapshot_seq: Option<u64>,
        completed_seq: Option<u64>,
        approvals: &[ApprovalRequest],
        questions: &[QuestionRequest],
    ) -> (Option<BuiltNotice>, HashSet<RequestKey>, u64) {
        let cutoff = snapshot_seq.unwrap_or(self.last_seen_seq);
        let reconciled_mark = cutoff.max(completed_seq.unwrap_or(cutoff));
        self.reconciled_seq = self.reconciled_seq.max(reconciled_mark);
        self.clear_catchup_pending();
        let sessions = &self.sessions;
        let resolved = &self.resolved_requests;
        self.active_deferred_questions.retain(|(sid, id), &seq| {
            let sid = sid.as_deref();
            seq > cutoff
                && !sessions.archived(sid)
                && !resolved.contains(&super::state::request_key(sid, id))
        });

        let mut live_keys: HashSet<RequestKey> = HashSet::new();
        let mut active: Vec<(RequestKey, Option<&str>)> = Vec::new();
        let items = approvals
            .iter()
            .map(|r| {
                (
                    r.id.trim(),
                    r.session_id.trim(),
                    Some(r.tool_name.trim()),
                    false,
                )
            })
            .chain(
                questions
                    .iter()
                    .filter(|r| !r.awaiting_parent)
                    .map(|r| (r.id.trim(), r.session_id.trim(), None, r.deferred)),
            );
        for (id, raw_sid, tool, deferred) in items {
            let sid = (!raw_sid.is_empty()).then_some(raw_sid);
            if id.is_empty() || self.sessions.archived(sid) || self.is_request_resolved(sid, id) {
                continue;
            }
            let key = (sid.map(str::to_owned), id.to_owned());
            self.verified_live_requests
                .upsert_max(key.clone(), reconciled_mark, MAX_DEDUP_KEYS);
            if deferred {
                self.active_deferred_questions.upsert_max(
                    key.clone(),
                    reconciled_mark,
                    MAX_DEDUP_KEYS,
                );
            }
            if live_keys.insert(key.clone())
                && prefs.approval
                && self.is_pending_eligible(sid, id, false)
            {
                active.push((key, tool));
            }
        }

        // 将晚于快照水位且尚未解决的实时审批/提问并入存活集，避免被旧快照误判消失。
        for ((sid, id), &seq) in self.notified_requests.iter() {
            if seq > cutoff
                && !self.sessions.archived(sid.as_deref())
                && !self.is_request_resolved(sid.as_deref(), id)
            {
                live_keys.insert((sid.clone(), id.clone()));
            }
        }
        for ((sid, id), &seq) in self.active_deferred_questions.iter() {
            if seq > cutoff
                && !self.sessions.archived(sid.as_deref())
                && !self.is_request_resolved(sid.as_deref(), id)
            {
                live_keys.insert((sid.clone(), id.clone()));
            }
        }

        // 仅对不晚于快照水位且从快照消失的历史请求标为已解决，防止重放弹窗并让指尖竞态点击安全退化。
        let vanished: Vec<RequestKey> = self
            .notified_requests
            .iter()
            .filter(|((sid, id), seq)| {
                **seq <= cutoff
                    && !is_key_live(&live_keys, sid.as_deref(), id)
                    && !self.is_request_resolved(sid.as_deref(), id)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for (sid, id) in vanished {
            self.mark_request_resolved(sid.as_deref(), &id);
        }

        if active.is_empty() {
            return (None, live_keys, reconciled_mark);
        }
        if active.len() == 1
            && let Some(((sid, id), tool)) = active.pop()
        {
            self.notified_requests
                .upsert_max((sid.clone(), id.clone()), cutoff, MAX_DEDUP_KEYS);
            let (kind, body) = match tool {
                Some(tool_name) => (NotifyTargetKind::Approval, approval_body(tool_name)),
                None => (NotifyTargetKind::Question, "等待回答".to_owned()),
            };
            return (
                Some(BuiltNotice {
                    payload: self.payload(hub_id, sid.as_deref(), kind, body, None, Some(&id)),
                    summary_keys: None,
                }),
                live_keys,
                reconciled_mark,
            );
        }
        let all_questions = active.iter().all(|(_, tool)| tool.is_none());
        let unresolved = active.len();
        let summary_keys: HashMap<RequestKey, bool> = active
            .iter()
            .map(|(key, tool)| (key.clone(), tool.is_none()))
            .collect();
        for (key, _) in active {
            self.notified_requests
                .upsert_max(key, cutoff, MAX_DEDUP_KEYS);
        }
        (
            Some(BuiltNotice {
                payload: build_summary_payload(hub_id, unresolved, all_questions, None),
                summary_keys: Some(summary_keys),
            }),
            live_keys,
            reconciled_mark,
        )
    }

    pub(super) fn drain_summary_with_resync_backup(
        &mut self,
        hub_id: &str,
        prefs: NotifyPrefs,
    ) -> Option<BuiltNotice> {
        let mut combined = std::mem::take(&mut self.resync_backup_pending);
        for (key, item) in std::mem::take(&mut self.catchup_pending) {
            if !combined.iter().any(|(k, _)| k == &key) {
                if combined.len() >= MAX_DEDUP_KEYS {
                    combined.pop_front();
                }
                combined.push_back((key, item));
            }
        }
        self.drain_pending_queue(hub_id, prefs, combined)
    }

    pub(super) fn drain_summary(
        &mut self,
        hub_id: &str,
        prefs: NotifyPrefs,
    ) -> Option<BuiltNotice> {
        let pending = std::mem::take(&mut self.catchup_pending);
        self.drain_pending_queue(hub_id, prefs, pending)
    }

    fn drain_pending_queue(
        &mut self,
        hub_id: &str,
        prefs: NotifyPrefs,
        mut pending: std::collections::VecDeque<(RequestKey, PendingCatchup)>,
    ) -> Option<BuiltNotice> {
        pending.retain(|((sid, id), _)| {
            !self.sessions.archived(sid.as_deref()) && !self.is_request_resolved(sid.as_deref(), id)
        });
        let unresolved = pending.len();
        if unresolved == 0 || !prefs.approval {
            return None;
        }
        let all_questions = pending.iter().all(|(_, item)| item.is_question);
        let single_target = (unresolved == 1).then(|| {
            let ((sid, req_id), item) = pending.front()?;
            let kind = summary_kind(item.is_question);
            NotifyTarget::new(hub_id, sid.as_deref(), kind, None, Some(req_id))
        });
        let summary_keys = single_target.is_none().then(|| {
            pending
                .iter()
                .map(|(key, item)| (key.clone(), item.is_question))
                .collect()
        });
        for (key, item) in pending {
            self.notified_requests
                .upsert_max(key, item.seq, MAX_DEDUP_KEYS);
        }
        Some(BuiltNotice {
            payload: build_summary_payload(hub_id, unresolved, all_questions, single_target),
            summary_keys,
        })
    }
}

fn summary_kind(all_questions: bool) -> NotifyTargetKind {
    if all_questions {
        NotifyTargetKind::Question
    } else {
        NotifyTargetKind::Approval
    }
}

pub(super) fn build_summary_payload(
    hub_id: &str,
    unresolved: usize,
    all_questions: bool,
    single_target: Option<Option<NotifyTarget>>,
) -> NotificationPayload {
    let target = match single_target {
        Some(target) => target,
        None => NotifyTarget::hub_summary(hub_id, summary_kind(all_questions)),
    };
    NotificationPayload {
        title: "MeshAgent".to_owned(),
        body: format!("有 {unresolved} 条待处理的审批或提问"),
        target,
        silent: false,
    }
}
