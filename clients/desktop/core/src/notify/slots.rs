//! 桌面端系统通知 5 槽优先级池与事件撤回规则（跨平台统一字符串 ID）：
//! - 同会话信息类通知原地替换，严禁用普通 `Done`/`Failed` 覆写同会话待决 `Approval`/`Question`；
//! - 槽位全为待决审批/提问时拒绝低优先级信息类通知淘汰它们；
//! - 窗口获焦触发 `dismiss_informational()` 后保留短时点击宽限映射，避免吞掉刚到达的点击回调；
//! - 配合 `slots_state.rs` 追踪 `last_seen_seq`、已归档会话、已解决请求与提问 `deferred` 属性。

#[path = "slots_state.rs"]
mod state;

use std::collections::HashSet;
use std::time::{Duration, Instant};

use mesh_connector::notify::{MAX_VISIBLE_NOTIFICATIONS, NotifyTarget, NotifyTargetKind};
use mesh_protocol::{Event, EventEnvelope};

pub(super) use state::LagSnapshot;
use state::{DecisionKind, SlotGuardState};

const MAX_ACTIVE_NOTIFICATIONS: usize = MAX_VISIBLE_NOTIFICATIONS;
const MAX_RECENT_INFORMATIONAL: usize = 32;
const RECENT_INFORMATIONAL_TTL: Duration = Duration::from_secs(2);

fn is_informational_target(target: &NotifyTarget) -> bool {
    matches!(
        target.kind,
        NotifyTargetKind::Done | NotifyTargetKind::Failed
    )
}

fn effective_session_id<'a>(envelope_sid: Option<&'a str>, event: &'a Event) -> Option<&'a str> {
    envelope_sid
        .map(str::trim)
        .filter(|sid| !sid.is_empty())
        .or_else(|| match event {
            Event::ApprovalRequested { request } if !request.session_id.trim().is_empty() => {
                Some(request.session_id.trim())
            }
            Event::QuestionRequested { request } if !request.session_id.trim().is_empty() => {
                Some(request.session_id.trim())
            }
            Event::SessionUpdated { session } if !session.id.trim().is_empty() => {
                Some(session.id.trim())
            }
            _ => None,
        })
}

struct Entry {
    id: String,
    target: Option<NotifyTarget>,
    generation: u64,
    allocated_at_seq: u64,
    request_gen: Option<u64>,
}

impl Entry {
    fn matches(&self, target: &NotifyTarget) -> bool {
        self.target.as_ref().is_some_and(|previous| {
            target.hub_id == previous.hub_id && target.session_id == previous.session_id
        })
    }

    fn is_informational(&self) -> bool {
        self.target.as_ref().is_none_or(is_informational_target)
    }
}

#[derive(Default)]
struct Slot {
    active: Option<Entry>,
}

struct RecentInformational {
    id: String,
    index: usize,
    hub_id: Option<String>,
    session_id: Option<String>,
    dismissed_at: Instant,
}

#[derive(Default)]
pub(super) struct NotificationSlots {
    entries: Vec<Slot>,
    generation: u64,
    recent_informational: Vec<RecentInformational>,
    guard: SlotGuardState,
}

impl NotificationSlots {
    pub(super) fn hub_epoch(&self, hub_id: &str) -> u64 {
        self.guard.hub_epoch(hub_id)
    }

    pub(super) fn active_hub_ids(&self) -> Vec<String> {
        let mut hubs = HashSet::new();
        for slot in &self.entries {
            if let Some(target) = slot.active.as_ref().and_then(|e| e.target.as_ref()) {
                hubs.insert(target.hub_id.clone());
            }
        }
        hubs.into_iter().collect()
    }

    /// 在槽位锁域内核验目标会话未归档且请求未解决后分配槽位；
    /// 槽位全为待决审批/提问时，低优先级信息类通知返回 `None`。
    pub(super) fn allocate(
        &mut self,
        target: Option<&NotifyTarget>,
    ) -> Option<(String, Option<String>)> {
        if target.is_some_and(|t| self.guard.is_target_blocked(t)) {
            return None;
        }
        self.prune_recent_informational();
        let index = self.pick_slot_index(target)?;

        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let id = format!("mesh-notify-{}-{generation}", std::process::id());
        let allocated_at_seq = target.map(|t| self.guard.last_seq(&t.hub_id)).unwrap_or(0);
        let request_gen = target.and_then(|t| {
            let kind = DecisionKind::from_target_kind(t.kind)?;
            let req_id = t.request_id.as_deref()?.trim();
            (!req_id.is_empty()).then(|| {
                self.guard
                    .current_request_gen(&t.hub_id, t.session_id.as_deref(), kind, req_id)
            })?
        });

        let slot = &mut self.entries[index];
        let evicted = slot.active.take().map(|entry| entry.id);
        slot.active = Some(Entry {
            id: id.clone(),
            target: target.cloned(),
            generation,
            allocated_at_seq,
            request_gen,
        });
        Some((id, evicted))
    }

    fn pick_slot_index(&mut self, target: Option<&NotifyTarget>) -> Option<usize> {
        let incoming_info = target.is_none_or(is_informational_target);
        if let Some(t) = target {
            let reusable = if incoming_info {
                self.find_slot(|e| e.matches(t) && e.is_informational())
            } else {
                self.find_slot(|e| {
                    e.matches(t) && e.target.as_ref().map(|prev| prev.kind) == Some(t.kind)
                })
                .or_else(|| self.find_slot(|e| e.matches(t) && e.is_informational()))
            };
            if let Some(idx) = reusable {
                return Some(idx);
            }
        }
        if let Some(idx) = self
            .entries
            .iter()
            .enumerate()
            .position(|(idx, slot)| slot.active.is_none() && !self.has_recent_grace(idx))
        {
            return Some(idx);
        }
        if self.entries.len() < MAX_ACTIVE_NOTIFICATIONS {
            self.entries.push(Slot::default());
            return Some(self.entries.len() - 1);
        }
        if let Some(idx) = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.active.is_none())
            .min_by_key(|(idx, _)| {
                self.recent_informational
                    .iter()
                    .rev()
                    .find(|item| item.index == *idx)
                    .map(|item| item.dismissed_at)
            })
            .map(|(idx, _)| idx)
        {
            return Some(idx);
        }
        if let Some(idx) = self.oldest_slot(Entry::is_informational) {
            return Some(idx);
        }
        if incoming_info {
            return None;
        }
        self.oldest_slot(|e| target.is_none_or(|t| !e.matches(t)))
            .or_else(|| self.oldest_slot(|_| true))
    }

    fn has_recent_grace(&self, index: usize) -> bool {
        self.recent_informational
            .iter()
            .any(|item| item.index == index)
    }

    fn find_slot(&self, mut pred: impl FnMut(&Entry) -> bool) -> Option<usize> {
        self.entries
            .iter()
            .position(|slot| slot.active.as_ref().is_some_and(&mut pred))
    }

    fn oldest_slot(&self, mut pred: impl FnMut(&Entry) -> bool) -> Option<usize> {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.active.as_ref().is_some_and(&mut pred))
            .min_by_key(|(_, slot)| slot.active.as_ref().map(|entry| entry.generation))
            .map(|(idx, _)| idx)
    }

    /// 按通知 ID 消费活跃槽位或短时宽限记录；仅返回 `true` 时允许路由点击，防过期或重复跳转。
    pub(super) fn remove_by_id(&mut self, notification_id: &str) -> bool {
        self.prune_recent_informational();
        for slot in &mut self.entries {
            if slot
                .active
                .take_if(|entry| entry.id == notification_id)
                .is_some()
            {
                return true;
            }
        }
        if let Some(pos) = self
            .recent_informational
            .iter()
            .position(|item| item.id == notification_id)
        {
            self.recent_informational.remove(pos);
            return true;
        }
        false
    }

    pub(super) fn clear_hub(&mut self, hub_id: &str) -> Vec<String> {
        self.guard.clear_hub(hub_id);
        self.recent_informational
            .retain(|item| item.hub_id.as_deref() != Some(hub_id));
        self.take_matching(|entry| entry.target.as_ref().is_some_and(|t| t.hub_id == hub_id))
    }

    pub(super) fn begin_stream_lag(&mut self, hub_id: &str, latest_seq: u64) -> LagSnapshot {
        let decision_gens = self
            .entries
            .iter()
            .filter_map(|slot| {
                let entry = slot.active.as_ref()?;
                let t = entry.target.as_ref()?;
                let kind = DecisionKind::from_target_kind(t.kind)?;
                let req_id = t.request_id.as_deref()?.trim();
                if t.hub_id != hub_id || req_id.is_empty() {
                    return None;
                }
                Some((
                    entry.id.clone(),
                    (
                        t.session_id.clone(),
                        kind,
                        req_id.to_owned(),
                        entry.request_gen,
                    ),
                ))
            })
            .collect();
        self.guard
            .begin_stream_lag(hub_id, latest_seq, decision_gens)
    }

    /// 断流对账：仅撤回发起 `ListPending` 前快照内已存在且已不在服务端待决列表中的旧通知，
    /// 并且仅在快照与当前均匹配同一有效 `request_gen`（绝不把 `None == None` 视作未变）时才标记 `resolved`。
    pub(super) fn reconcile_pending(
        &mut self,
        hub_id: &str,
        snapshot: &LagSnapshot,
        live_approvals: &HashSet<(Option<String>, String)>,
        live_questions: &HashSet<(Option<String>, String)>,
    ) -> Vec<String> {
        if !self.guard.lag_epoch_matches(hub_id, snapshot.lag_epoch) {
            return Vec::new();
        }
        self.guard
            .prune_snapshot_questions(hub_id, &snapshot.question_gens, live_questions);
        let mut stale_resolved = Vec::new();
        let dismissed = take_matching_slots(&mut self.entries, |entry| {
            let Some((sid, kind, req_id, snap_gen)) = snapshot.decision_gens.get(&entry.id) else {
                return false;
            };
            let key = (sid.clone(), req_id.clone());
            let still_live = match kind {
                DecisionKind::Approval => live_approvals.contains(&key),
                DecisionKind::Question => live_questions.contains(&key),
            };
            if !still_live {
                stale_resolved.push((key.0, *kind, key.1, *snap_gen));
            }
            !still_live
        });
        for (sid, kind, req_id, snap_gen) in stale_resolved {
            if let Some(expected_gen) = snap_gen
                && self
                    .guard
                    .current_request_gen(hub_id, sid.as_deref(), kind, &req_id)
                    == Some(expected_gen)
            {
                self.guard
                    .mark_resolved(hub_id, sid.as_deref(), kind, &req_id);
            }
        }
        dismissed
    }

    pub(super) fn dismiss_session(&mut self, hub_id: &str, session_id: &str) -> Vec<String> {
        self.retain_recent_excluding_session(hub_id, session_id);
        self.take_matching(|entry| {
            entry
                .target
                .as_ref()
                .is_some_and(|t| t.hub_id == hub_id && t.session_id.as_deref() == Some(session_id))
        })
    }

    fn dismiss_session_informational(
        &mut self,
        hub_id: &str,
        session_id: &str,
        event_seq: u64,
    ) -> Vec<String> {
        self.retain_recent_excluding_session(hub_id, session_id);
        self.take_matching(|entry| {
            entry.is_informational()
                && (event_seq == 0 || entry.allocated_at_seq <= event_seq)
                && entry.target.as_ref().is_some_and(|t| {
                    t.hub_id == hub_id && t.session_id.as_deref() == Some(session_id)
                })
        })
    }

    fn dismiss_request(
        &mut self,
        hub_id: &str,
        session_id: Option<&str>,
        kind: NotifyTargetKind,
        decision_kind: DecisionKind,
        request_id: &str,
    ) -> Vec<String> {
        let clean = request_id.trim();
        if clean.is_empty() {
            return Vec::new();
        }
        self.guard
            .mark_resolved(hub_id, session_id, decision_kind, clean);
        self.take_matching(|entry| {
            entry.target.as_ref().is_some_and(|t| {
                t.hub_id == hub_id
                    && t.kind == kind
                    && t.request_id.as_deref() == Some(clean)
                    && (session_id.is_none() || t.session_id.as_deref() == session_id)
            })
        })
    }

    fn dismiss_session_decisions(
        &mut self,
        hub_id: &str,
        session_id: &str,
        event_seq: u64,
        dismiss_all_questions: bool,
    ) -> Vec<String> {
        let guard = &self.guard;
        let dismissed = take_matching_slots(&mut self.entries, |entry| {
            if event_seq > 0 && entry.allocated_at_seq > event_seq {
                return false;
            }
            let Some(t) = entry.target.as_ref() else {
                return false;
            };
            if t.hub_id != hub_id || t.session_id.as_deref() != Some(session_id) {
                return false;
            }
            match t.kind {
                NotifyTargetKind::Approval => true,
                NotifyTargetKind::Question => {
                    dismiss_all_questions
                        || !guard.is_question_deferred(hub_id, session_id, t.request_id.as_deref())
                }
                _ => false,
            }
        });
        self.guard
            .prune_session_questions(hub_id, session_id, dismiss_all_questions);
        dismissed
    }

    pub(super) fn dismiss_informational(&mut self) -> Vec<String> {
        self.prune_recent_informational();
        let mut ids = Vec::new();
        for index in 0..self.entries.len() {
            let Some(entry) = self.entries[index]
                .active
                .take_if(|entry| entry.is_informational())
            else {
                continue;
            };
            ids.push(entry.id.clone());
            self.remember_dismissed_informational(index, entry);
        }
        ids
    }

    pub(super) fn dismiss_for_events(
        &mut self,
        hub_id: &str,
        events: &[EventEnvelope],
    ) -> Vec<String> {
        let mut dismissed = Vec::new();
        for env in events {
            if !self.guard.accept_seq(hub_id, env.seq) {
                continue;
            }
            let sid = effective_session_id(env.session_id.as_deref(), &env.event);
            match &env.event {
                Event::ApprovalRequested { request } => {
                    self.guard.mark_requested(
                        hub_id,
                        sid,
                        DecisionKind::Approval,
                        &request.id,
                        None,
                    );
                }
                Event::QuestionRequested { request } => {
                    self.guard.mark_requested(
                        hub_id,
                        sid,
                        DecisionKind::Question,
                        &request.id,
                        Some(request.deferred),
                    );
                }
                Event::ApprovalResolved { approval_id, .. } => {
                    dismissed.extend(self.dismiss_request(
                        hub_id,
                        sid,
                        NotifyTargetKind::Approval,
                        DecisionKind::Approval,
                        approval_id,
                    ));
                }
                Event::QuestionResolved { question_id, .. } => {
                    dismissed.extend(self.dismiss_request(
                        hub_id,
                        sid,
                        NotifyTargetKind::Question,
                        DecisionKind::Question,
                        question_id,
                    ));
                }
                Event::SessionUpdated { session } if session.archived => {
                    let clean_sid = session.id.trim();
                    if !clean_sid.is_empty() {
                        self.guard.mark_archived(hub_id, clean_sid);
                        dismissed.extend(self.dismiss_session(hub_id, clean_sid));
                    }
                }
                Event::SessionUpdated { session } => {
                    let clean_sid = session.id.trim();
                    if !clean_sid.is_empty() {
                        self.guard.mark_unarchived(hub_id, clean_sid);
                        if !session.unread {
                            self.guard.record_finish(hub_id, clean_sid, None);
                            dismissed.extend(
                                self.dismiss_session_informational(hub_id, clean_sid, env.seq),
                            );
                        }
                    }
                }
                Event::TurnFinished {
                    turn_id,
                    ok,
                    interrupted,
                    ..
                } => {
                    if let Some(session_id) = sid {
                        self.guard.record_finish(
                            hub_id,
                            session_id,
                            (!*interrupted).then_some(turn_id),
                        );
                        dismissed.extend(self.dismiss_session_decisions(
                            hub_id,
                            session_id,
                            env.seq,
                            !*ok || *interrupted,
                        ));
                    }
                }
                _ => {}
            }
        }
        dismissed
    }

    fn take_matching(&mut self, predicate: impl FnMut(&Entry) -> bool) -> Vec<String> {
        take_matching_slots(&mut self.entries, predicate)
    }

    fn retain_recent_excluding_session(&mut self, hub_id: &str, session_id: &str) {
        self.recent_informational.retain(|item| {
            !(item.hub_id.as_deref() == Some(hub_id)
                && item.session_id.as_deref() == Some(session_id))
        });
    }

    fn prune_recent_informational(&mut self) {
        let now = Instant::now();
        self.recent_informational.retain(|item| {
            now.saturating_duration_since(item.dismissed_at) <= RECENT_INFORMATIONAL_TTL
        });
    }

    fn remember_dismissed_informational(&mut self, index: usize, entry: Entry) {
        let (hub_id, session_id) = match entry.target {
            Some(target) => (Some(target.hub_id), target.session_id),
            None => (None, None),
        };
        if self.recent_informational.len() >= MAX_RECENT_INFORMATIONAL {
            let overflow = self.recent_informational.len() + 1 - MAX_RECENT_INFORMATIONAL;
            self.recent_informational.drain(..overflow);
        }
        self.recent_informational.push(RecentInformational {
            id: entry.id,
            index,
            hub_id,
            session_id,
            dismissed_at: Instant::now(),
        });
    }
}

fn take_matching_slots(
    slots: &mut [Slot],
    mut predicate: impl FnMut(&Entry) -> bool,
) -> Vec<String> {
    let mut ids = Vec::new();
    for slot in slots {
        if let Some(entry) = slot.active.take_if(|entry| predicate(entry)) {
            ids.push(entry.id);
        }
    }
    ids
}

#[cfg(test)]
#[path = "slots_tests.rs"]
mod tests;

#[cfg(test)]
#[test]
fn late_done_after_read() {
    let mut slots = NotificationSlots::default();
    let done = NotifyTarget::new("h", Some("s"), NotifyTargetKind::Done, Some("t1"), None).unwrap();
    let session:mesh_protocol::Session=serde_json::from_value(serde_json::json!({
       "id":"s","title":"任务","provider":"codex","model":"test","status":"idle","permission":"auto",
       "archived":false,"unread":false,"created_at":0,"updated_at":1,"context_limit":0,"context_used":null
    })).unwrap();
    let finish = tests::seq_envelope(10, Some("s"), tests::turn_finished(true, false));
    let read = tests::seq_envelope(
        11,
        Some("s"),
        Event::SessionUpdated {
            session: Box::new(session),
        },
    );
    assert!(
        slots
            .dismiss_for_events("h", &[finish.clone(), read])
            .is_empty()
    );
    assert!(slots.allocate(Some(&done)).is_none());
    let mut newer = finish;
    newer.seq = 12;
    if let Event::TurnFinished { turn_id, .. } = &mut newer.event {
        *turn_id = "t2".into();
    }
    slots.dismiss_for_events("h", &[newer]);
    assert!(slots.allocate(Some(&done)).is_none());
    assert!(
        slots
            .allocate(Some(&NotifyTarget {
                turn_id: Some("t2".into()),
                ..done
            }))
            .is_some()
    );
}
