//! 通知事件撤回计算与有效会话 ID 解析工具。

use mesh_protocol::{Event, EventEnvelope};

use super::ring::SentTargetRing;
use super::state::{HubNotifyState, RequestKey};
use super::target::{MAX_TITLE_CHARS, sanitize_notice_text};
use super::{BuiltNotice, NotifyPrefs};

/// 在单次事件锁域内同步计算撤回 ID 与待展示载荷（返回是否真正推进了 `last_seen_seq`）。
pub(super) fn process_envelope_in_state(
    state: &mut HubNotifyState,
    ring: &mut SentTargetRing,
    prefs: NotifyPrefs,
    hub_id: &str,
    envelope: &EventEnvelope,
) -> (Vec<BuiltNotice>, Vec<i32>, bool) {
    if envelope.seq <= state.last_seen_seq {
        return (Vec::new(), Vec::new(), false);
    }
    let sid = effective_session_id(envelope.session_id.as_deref(), &envelope.event);
    let mut out = Vec::new();
    let outcome = dismissals_in_ring(ring, state, hub_id, sid, &envelope.event, envelope.seq);
    for (sid_r, req_r) in outcome.resolved_keys {
        state.mark_request_resolved(sid_r.as_deref(), &req_r);
    }
    out.extend(outcome.refreshed_summaries);
    let dismiss_ids = outcome.dismiss_ids;
    if let Some(target_seq) = state.catchup_until {
        if envelope.seq <= target_seq {
            state.apply_state_event(envelope.seq, sid, &envelope.event);
            state.track_catchup_event(envelope.seq, sid, &envelope.event);
            if let Some(sid) = sid {
                match &envelope.event {
                    Event::SessionUpdated { session } => {
                        if !session.unread || session.archived {
                            state.completions.retain(|(key, _)| key != sid);
                        } else if state.resuming
                            && !state.completions.iter().any(|(key, _)| key == sid)
                        {
                            if state.completions.len() >= super::MAX_VISIBLE_NOTIFICATIONS {
                                state.completions.pop_front();
                            }
                            state.completions.push_back((sid.to_owned(), None));
                        }
                    }
                    Event::TurnStarted { .. } => state.completions.retain(|(key, _)| key != sid),
                    Event::TurnFinished { .. } => {
                        let notice = state.handle_live_event(
                            hub_id,
                            prefs,
                            envelope.seq,
                            Some(sid),
                            &envelope.event,
                        );
                        if let Some((_, slot)) =
                            state.completions.iter_mut().find(|(key, _)| key == sid)
                            && notice.is_some()
                        {
                            *slot = notice;
                        }
                    }
                    _ => {}
                }
            }
            if envelope.seq >= target_seq {
                out.extend(state.finish_catchup(hub_id, prefs));
            }
            return (out, dismiss_ids, true);
        }
        out.extend(state.finish_catchup(hub_id, prefs));
    }
    state.apply_state_event(envelope.seq, sid, &envelope.event);
    if let Some(payload) =
        state.handle_live_event(hub_id, prefs, envelope.seq, sid, &envelope.event)
    {
        out.push(BuiltNotice {
            payload,
            summary_keys: None,
        });
    }
    (out, dismiss_ids, true)
}

pub(super) struct DismissOutcome {
    pub(super) dismiss_ids: Vec<i32>,
    pub(super) resolved_keys: Vec<RequestKey>,
    pub(super) refreshed_summaries: Vec<BuiltNotice>,
}

pub(super) fn approval_body(tool_name: &str) -> String {
    let clean = sanitize_notice_text(tool_name, MAX_TITLE_CHARS);
    if clean.is_empty() {
        "等待审批".to_owned()
    } else {
        format!("等待审批：{clean}")
    }
}

pub(super) fn dismissals_in_ring(
    ring: &mut SentTargetRing,
    state: &HubNotifyState,
    hub_id: &str,
    sid: Option<&str>,
    event: &Event,
    event_seq: u64,
) -> DismissOutcome {
    let (dismiss_ids, resolved_keys, refreshed_summaries) = match event {
        Event::ApprovalResolved { approval_id, .. } => {
            let (ids, refreshed) = ring.dismiss_request(hub_id, sid, approval_id);
            (ids, Vec::new(), refreshed)
        }
        Event::QuestionResolved { question_id, .. } => {
            let (ids, refreshed) = ring.dismiss_request(hub_id, sid, question_id);
            (ids, Vec::new(), refreshed)
        }
        Event::SessionUpdated { session } if session.archived => {
            let (ids, refreshed) = ring.dismiss_session_at(hub_id, session.id.trim(), event_seq);
            (
                ids,
                Vec::new(),
                refreshed.into_iter().map(|(_, notice)| notice).collect(),
            )
        }
        Event::SessionUpdated { session } if !session.unread => (
            ring.dismiss_session_informational(hub_id, session.id.trim()),
            Vec::new(),
            Vec::new(),
        ),
        Event::TurnFinished {
            turn_id,
            ok,
            interrupted,
            ..
        } => match sid {
            Some(session_id) => ring.dismiss_session_decisions_at(
                hub_id,
                session_id,
                event_seq,
                |rid, is_question| {
                    let key = super::state::request_key(Some(session_id), rid);
                    state
                        .request_turns
                        .get(&key)
                        .is_some_and(|owner| owner != turn_id)
                        || (is_question
                            && *ok
                            && !*interrupted
                            && state.is_deferred_question(Some(session_id), rid))
                },
            ),
            None => (Vec::new(), Vec::new(), Vec::new()),
        },
        _ => (Vec::new(), Vec::new(), Vec::new()),
    };
    DismissOutcome {
        dismiss_ids,
        resolved_keys,
        refreshed_summaries,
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
