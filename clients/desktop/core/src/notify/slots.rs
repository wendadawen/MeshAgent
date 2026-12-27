//! 桌面端系统通知 5 槽优先级池与事件撤回规则（跨平台统一字符串 ID）：
//! - 同会话信息类通知原地替换，严禁用普通 `Done`/`Failed` 覆写同会话待决 `Approval`/`Question`；
//! - 槽位全为待决审批/提问时拒绝低优先级信息类通知淘汰它们；
//! - 窗口获焦触发 `dismiss_informational()` 后保留短时点击宽限映射，避免吞掉刚到达的点击回调。

use std::time::{Duration, Instant};

use mesh_connector::notify::{MAX_VISIBLE_NOTIFICATIONS, NotifyTarget, NotifyTargetKind};
use mesh_protocol::{Event, EventEnvelope};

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
}

impl NotificationSlots {
    /// 分配通知槽位并返回 `(新通知 ID, 被替换或淘汰的旧通知 ID)`；
    /// 槽位全为待决审批/提问时，低优先级信息类通知返回 `None`。
    pub(super) fn allocate(
        &mut self,
        target: Option<&NotifyTarget>,
    ) -> Option<(String, Option<String>)> {
        self.prune_recent_informational();
        let index = self.pick_slot_index(target)?;

        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let id = format!("mesh-notify-{}-{generation}", std::process::id());

        let slot = &mut self.entries[index];
        let evicted = slot.active.take().map(|entry| entry.id);
        slot.active = Some(Entry {
            id: id.clone(),
            target: target.cloned(),
            generation,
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
        self.recent_informational
            .retain(|item| item.hub_id.as_deref() != Some(hub_id));
        self.take_matching(|entry| entry.target.as_ref().is_some_and(|t| t.hub_id == hub_id))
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

    fn dismiss_session_informational(&mut self, hub_id: &str, session_id: &str) -> Vec<String> {
        self.retain_recent_excluding_session(hub_id, session_id);
        self.take_matching(|entry| {
            entry.is_informational()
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
        request_id: &str,
    ) -> Vec<String> {
        let clean = request_id.trim();
        if clean.is_empty() {
            return Vec::new();
        }
        self.take_matching(|entry| {
            entry.target.as_ref().is_some_and(|t| {
                t.hub_id == hub_id
                    && t.kind == kind
                    && t.request_id.as_deref() == Some(clean)
                    && t.session_id.as_deref() == session_id
            })
        })
    }

    fn dismiss_session_decisions(
        &mut self,
        hub_id: &str,
        session_id: &str,
        include_questions: bool,
    ) -> Vec<String> {
        self.take_matching(|entry| {
            entry.target.as_ref().is_some_and(|t| {
                t.hub_id == hub_id
                    && t.session_id.as_deref() == Some(session_id)
                    && (t.kind == NotifyTargetKind::Approval
                        || (include_questions && t.kind == NotifyTargetKind::Question))
            })
        })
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
            let sid = effective_session_id(env.session_id.as_deref(), &env.event);
            match &env.event {
                Event::ApprovalResolved { approval_id, .. } => {
                    dismissed.extend(self.dismiss_request(
                        hub_id,
                        sid,
                        NotifyTargetKind::Approval,
                        approval_id,
                    ));
                }
                Event::QuestionResolved { question_id, .. } => {
                    dismissed.extend(self.dismiss_request(
                        hub_id,
                        sid,
                        NotifyTargetKind::Question,
                        question_id,
                    ));
                }
                Event::SessionUpdated { session } if session.archived => {
                    let clean_sid = session.id.trim();
                    if !clean_sid.is_empty() {
                        dismissed.extend(self.dismiss_session(hub_id, clean_sid));
                    }
                }
                Event::SessionUpdated { session } if !session.unread => {
                    let clean_sid = session.id.trim();
                    if !clean_sid.is_empty() {
                        dismissed.extend(self.dismiss_session_informational(hub_id, clean_sid));
                    }
                }
                Event::TurnFinished {
                    ok, interrupted, ..
                } => {
                    if let Some(session_id) = sid {
                        dismissed.extend(self.dismiss_session_decisions(
                            hub_id,
                            session_id,
                            !*ok || *interrupted,
                        ));
                    }
                }
                _ => {}
            }
        }
        dismissed
    }

    fn take_matching(&mut self, mut predicate: impl FnMut(&Entry) -> bool) -> Vec<String> {
        let mut ids = Vec::new();
        for slot in &mut self.entries {
            if let Some(entry) = slot.active.take_if(|entry| predicate(entry)) {
                ids.push(entry.id);
            }
        }
        ids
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

#[cfg(test)]
#[path = "slots_tests.rs"]
mod tests;
