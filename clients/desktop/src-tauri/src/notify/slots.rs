//! 每个系统通知槽位维护有界展示上限（封顶 5 条）与事件撤回规则：
//! - 同会话信息类通知原地替换，严禁用普通 `Done`/`Failed` 覆写同会话待决 `Approval`/`Question`；
//! - macOS 通道串行化系统发送与撤销，并保留前台聚焦触发 `dismiss_informational()` 后的短时点击宽限映射，避免吞掉通知点击跳转；
//! - Windows / Linux 复用同一槽位池分配递增插件 ID 并在替换/撤回时返回待移除 ID。

use super::NotifyTarget;
use mesh_connector::notify::{FIRST_NOTIFICATION_ID, MAX_VISIBLE_NOTIFICATIONS, NotifyTargetKind};
use mesh_protocol::{Event, EventEnvelope};
#[cfg(any(target_os = "macos", test))]
use std::sync::Arc;
use std::time::{Duration, Instant};
#[cfg(any(target_os = "macos", test))]
use tokio::sync::{Mutex, oneshot};

const MAX_ACTIVE_NOTIFICATIONS: usize = MAX_VISIBLE_NOTIFICATIONS;
const MAX_RECENT_INFORMATIONAL: usize = 32;
const RECENT_INFORMATIONAL_TTL: Duration = Duration::from_secs(2);

#[cfg(target_os = "macos")]
pub(super) fn macos_notification_prefix() -> String {
    format!("mesh-notify-{}-", std::process::id())
}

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

pub(super) struct Allocation {
    index: usize,
    generation: u64,
    #[cfg(any(not(target_os = "macos"), test))]
    plugin_id: i32,
    #[cfg(any(target_os = "macos", test))]
    lane: Arc<Mutex<()>>,
    #[cfg(any(target_os = "macos", test))]
    hard_cancel: oneshot::Receiver<()>,
    #[cfg(any(target_os = "macos", test))]
    soft_dismiss: oneshot::Receiver<()>,
}

impl Allocation {
    #[cfg(target_os = "macos")]
    pub(super) fn notification_id(&self) -> String {
        format!("{}{}", macos_notification_prefix(), self.index)
    }

    #[cfg(any(not(target_os = "macos"), test))]
    pub(super) fn plugin_id(&self) -> i32 {
        self.plugin_id
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub(super) fn slot_key(&self) -> (usize, u64) {
        (self.index, self.generation)
    }

    /// 等待排队/授权时可立即取消；已提交给系统后优先消费已就绪 `response`，
    /// 仅由前台聚焦触发的软撤回在关闭横幅后惰性起表保留短时宽限，避免吞掉正在派发的点击回调。
    #[cfg(any(target_os = "macos", test))]
    pub(super) async fn deliver<T, R, G>(
        &mut self,
        authorize: impl Future<Output = bool>,
        send: impl Future<Output = Option<R>>,
        close: impl Future<Output = ()>,
        dismiss_grace: impl FnOnce() -> G,
    ) -> Option<T>
    where
        R: Future<Output = T>,
        G: Future<Output = ()>,
    {
        let _guard = tokio::select! {
            biased;
            _ = &mut self.hard_cancel => return None,
            _ = &mut self.soft_dismiss => return None,
            guard = self.lane.lock() => guard,
        };
        tokio::select! {
            biased;
            _ = &mut self.hard_cancel => return None,
            _ = &mut self.soft_dismiss => return None,
            allowed = authorize => if !allowed { return None },
        }
        let response = send.await?;
        let mut response = std::pin::pin!(response);
        tokio::select! {
            biased;
            result = &mut response => Some(result),
            _ = &mut self.hard_cancel => {
                close.await;
                None
            }
            _ = &mut self.soft_dismiss => {
                close.await;
                let grace = dismiss_grace();
                tokio::select! {
                    biased;
                    result = &mut response => Some(result),
                    _ = &mut self.hard_cancel => None,
                    _ = grace => None,
                }
            }
        }
    }
}

struct Entry {
    target: Option<NotifyTarget>,
    generation: u64,
    plugin_id: i32,
    #[cfg(any(target_os = "macos", test))]
    _hard_cancel: oneshot::Sender<()>,
    #[cfg(any(target_os = "macos", test))]
    soft_dismiss: Option<oneshot::Sender<()>>,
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
    #[cfg(any(target_os = "macos", test))]
    lane: Arc<Mutex<()>>,
    active: Option<Entry>,
}

struct RecentInformational {
    index: usize,
    generation: u64,
    #[cfg(any(not(target_os = "macos"), test))]
    plugin_id: i32,
    hub_id: Option<String>,
    session_id: Option<String>,
    dismissed_at: Instant,
    #[cfg(any(target_os = "macos", test))]
    _hard_cancel: oneshot::Sender<()>,
}

pub(super) struct NotificationSlots {
    entries: Vec<Slot>,
    generation: u64,
    next_plugin_id: i32,
    #[cfg(any(not(target_os = "macos"), test))]
    clear_generation: u64,
    recent_informational: Vec<RecentInformational>,
}

impl Default for NotificationSlots {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            generation: 0,
            next_plugin_id: FIRST_NOTIFICATION_ID,
            #[cfg(any(not(target_os = "macos"), test))]
            clear_generation: 0,
            recent_informational: Vec::new(),
        }
    }
}

impl NotificationSlots {
    /// 分配通知槽位并返回 `(槽位分配句柄, 被原地替换或淘汰的旧插件通知 ID)`；
    /// 槽位全为待决审批/提问时，低优先级信息类通知返回 `None` 避免淘汰待决决策。
    pub(super) fn allocate(
        &mut self,
        target: Option<&NotifyTarget>,
    ) -> Option<(Allocation, Option<i32>)> {
        self.prune_recent_informational();
        let index = self.pick_slot_index(target)?;

        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let plugin_id = self.next_plugin_id;
        self.next_plugin_id = if plugin_id >= i32::MAX - 1 {
            FIRST_NOTIFICATION_ID
        } else {
            plugin_id + 1
        };

        let slot = &mut self.entries[index];
        let displaced_id = slot.active.take().map(|entry| entry.plugin_id);
        #[cfg(any(target_os = "macos", test))]
        let (hard_cancel_tx, hard_cancel) = oneshot::channel();
        #[cfg(any(target_os = "macos", test))]
        let (soft_dismiss_tx, soft_dismiss) = oneshot::channel();
        slot.active = Some(Entry {
            target: target.cloned(),
            generation,
            plugin_id,
            #[cfg(any(target_os = "macos", test))]
            _hard_cancel: hard_cancel_tx,
            #[cfg(any(target_os = "macos", test))]
            soft_dismiss: Some(soft_dismiss_tx),
        });
        let allocation = Allocation {
            index,
            generation,
            #[cfg(any(not(target_os = "macos"), test))]
            plugin_id,
            #[cfg(any(target_os = "macos", test))]
            lane: Arc::clone(&slot.lane),
            #[cfg(any(target_os = "macos", test))]
            hard_cancel,
            #[cfg(any(target_os = "macos", test))]
            soft_dismiss,
        };
        Some((allocation, displaced_id))
    }

    fn pick_slot_index(&mut self, target: Option<&NotifyTarget>) -> Option<usize> {
        let incoming_info = target.is_none_or(is_informational_target);
        // 禁止用 Done/Failed 覆写同会话待决 Approval/Question，也禁止不同决策类型（Question vs Approval）互覆。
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
        // 优先分配不处于点击宽限期的空闲槽位，避免抢占仍在宽限窗口的槽位。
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
        // 所有槽位都已创建且均有宽限记录时，淘汰宽限期最早到期（最旧）的空闲槽位。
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
        // 优先淘汰最旧的普通完成/失败通知；全为决策通知时拒绝让信息类通知淘汰任意待决审批/提问。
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

    /// 结束一次通知投递：若仍在活跃槽位或处于 `dismiss_informational` 短时宽限映射内则返回 `true` 允许路由点击。
    pub(super) fn complete(&mut self, allocation: &Allocation) -> bool {
        self.prune_recent_informational();
        if self
            .entries
            .get_mut(allocation.index)
            .and_then(|slot| {
                slot.active
                    .take_if(|entry| entry.generation == allocation.generation)
            })
            .is_some()
        {
            return true;
        }
        if let Some(pos) = self.recent_informational.iter().position(|item| {
            item.index == allocation.index && item.generation == allocation.generation
        }) {
            self.recent_informational.remove(pos);
            return true;
        }
        false
    }

    #[cfg(any(not(target_os = "macos"), test))]
    pub(super) fn clear_generation(&self) -> u64 {
        self.clear_generation
    }

    /// 检查同步预占的槽位是否仍处于活跃状态（未被撤回、清理或新通知覆写）。
    #[cfg(any(not(target_os = "macos"), test))]
    pub(super) fn is_allocation_active(&self, allocation: &Allocation) -> bool {
        self.entries
            .get(allocation.index)
            .and_then(|slot| slot.active.as_ref())
            .is_some_and(|entry| entry.generation == allocation.generation)
    }

    /// 按插件通知 ID 消费活跃槽位或有效短时宽限记录；仅返回 `true` 时才允许路由点击，杜绝过期或重复点击跳转。
    #[cfg(any(not(target_os = "macos"), test))]
    pub(super) fn remove_by_plugin_id(&mut self, plugin_id: i32) -> bool {
        self.prune_recent_informational();
        for slot in &mut self.entries {
            if slot
                .active
                .take_if(|entry| entry.plugin_id == plugin_id)
                .is_some()
            {
                return true;
            }
        }
        if let Some(pos) = self
            .recent_informational
            .iter()
            .position(|item| item.plugin_id == plugin_id)
        {
            self.recent_informational.remove(pos);
            return true;
        }
        false
    }

    #[cfg(any(all(unix, not(target_os = "macos")), test))]
    pub(super) fn complete_by_key(&mut self, index: usize, generation: u64) {
        if let Some(slot) = self.entries.get_mut(index) {
            slot.active.take_if(|entry| entry.generation == generation);
        }
    }

    pub(super) fn clear_hub(&mut self, hub_id: &str) -> Vec<i32> {
        #[cfg(any(not(target_os = "macos"), test))]
        {
            self.clear_generation = self.clear_generation.wrapping_add(1);
        }
        self.recent_informational
            .retain(|item| item.hub_id.as_deref() != Some(hub_id));
        self.take_matching(|entry| entry.target.as_ref().is_some_and(|t| t.hub_id == hub_id))
    }

    pub(super) fn dismiss_session(&mut self, hub_id: &str, session_id: &str) -> Vec<i32> {
        self.retain_recent_excluding_session(hub_id, session_id);
        self.take_matching(|entry| {
            entry
                .target
                .as_ref()
                .is_some_and(|t| t.hub_id == hub_id && t.session_id.as_deref() == Some(session_id))
        })
    }

    pub(super) fn dismiss_session_informational(
        &mut self,
        hub_id: &str,
        session_id: &str,
    ) -> Vec<i32> {
        self.retain_recent_excluding_session(hub_id, session_id);
        self.take_matching(|entry| {
            entry.is_informational()
                && entry.target.as_ref().is_some_and(|t| {
                    t.hub_id == hub_id && t.session_id.as_deref() == Some(session_id)
                })
        })
    }

    pub(super) fn dismiss_request(
        &mut self,
        hub_id: &str,
        session_id: Option<&str>,
        kind: NotifyTargetKind,
        request_id: &str,
    ) -> Vec<i32> {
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

    pub(super) fn dismiss_session_decisions(
        &mut self,
        hub_id: &str,
        session_id: &str,
        include_questions: bool,
    ) -> Vec<i32> {
        self.take_matching(|entry| {
            entry.target.as_ref().is_some_and(|t| {
                t.hub_id == hub_id
                    && t.session_id.as_deref() == Some(session_id)
                    && (t.kind == NotifyTargetKind::Approval
                        || (include_questions && t.kind == NotifyTargetKind::Question))
            })
        })
    }

    /// 回到前台时撤回普通完成/失败提醒，保留待决审批/提问与短时点击宽限映射。
    pub(super) fn dismiss_informational(&mut self) -> Vec<i32> {
        self.prune_recent_informational();
        let mut ids = Vec::new();
        for index in 0..self.entries.len() {
            let Some(entry) = self.entries[index]
                .active
                .take_if(|entry| entry.is_informational())
            else {
                continue;
            };
            ids.push(entry.plugin_id);
            self.remember_dismissed_informational(index, entry);
        }
        ids
    }

    /// 收到实时事件流时自动撤回已解决审批/提问、归档或已读会话及结束回合的过期通知。
    pub(super) fn handle_events(&mut self, hub_id: &str, events: &[EventEnvelope]) -> Vec<i32> {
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

    #[cfg(target_os = "macos")]
    pub(super) fn has_active_id(&self, id: &str) -> bool {
        let prefix = macos_notification_prefix();
        let Some(index) = id
            .strip_prefix(&prefix)
            .and_then(|s| s.parse::<usize>().ok())
        else {
            return false;
        };
        self.entries
            .get(index)
            .is_some_and(|slot| slot.active.is_some())
    }

    fn take_matching(&mut self, mut predicate: impl FnMut(&Entry) -> bool) -> Vec<i32> {
        let mut ids = Vec::new();
        for slot in &mut self.entries {
            if let Some(entry) = slot.active.take_if(|entry| predicate(entry)) {
                ids.push(entry.plugin_id);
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
        #[cfg(any(target_os = "macos", test))]
        let mut entry = entry;
        #[cfg(any(target_os = "macos", test))]
        if let Some(tx) = entry.soft_dismiss.take() {
            let _ = tx.send(());
        }
        let (hub_id, session_id) = match entry.target {
            Some(target) => (Some(target.hub_id), target.session_id),
            None => (None, None),
        };
        if self.recent_informational.len() >= MAX_RECENT_INFORMATIONAL {
            let overflow = self.recent_informational.len() + 1 - MAX_RECENT_INFORMATIONAL;
            self.recent_informational.drain(..overflow);
        }
        self.recent_informational.push(RecentInformational {
            index,
            generation: entry.generation,
            #[cfg(any(not(target_os = "macos"), test))]
            plugin_id: entry.plugin_id,
            hub_id,
            session_id,
            dismissed_at: Instant::now(),
            #[cfg(any(target_os = "macos", test))]
            _hard_cancel: entry._hard_cancel,
        });
    }
}

#[cfg(test)]
#[path = "slots_tests.rs"]
mod tests;
