//! 有界通知槽位池：将活跃通知数与系统通知 ID 严格收敛在固定上限内，按会话/请求去重并支持 LRU 淘汰。

use super::NotifyTarget;

pub(super) const MAX_ACTIVE_NOTIFICATIONS: usize = 64;

pub(super) struct SlotAllocation<H> {
    pub(super) slot_idx: usize,
    pub(super) notification_id: String,
    pub(super) generation: u64,
    pub(super) displaced_handle: Option<H>,
}

struct SlotEntry<H> {
    key: String,
    hub_id: Option<String>,
    generation: u64,
    last_used: u64,
    handle: Option<H>,
}

pub(super) struct NotificationSlots<H> {
    entries: Vec<Option<SlotEntry<H>>>,
    next_gen: u64,
    clock: u64,
    anon_seq: u64,
}

impl<H> Default for NotificationSlots<H> {
    fn default() -> Self {
        Self::with_capacity(MAX_ACTIVE_NOTIFICATIONS)
    }
}

impl<H> NotificationSlots<H> {
    pub(super) fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(1);
        let mut entries = Vec::with_capacity(cap);
        entries.resize_with(cap, || None);
        Self {
            entries,
            next_gen: 0,
            clock: 0,
            anon_seq: 0,
        }
    }

    /// 为通知分配或复用槽位；若覆盖同键旧通知或触发 LRU 淘汰，则返回被替换任务的句柄供立即取消。
    pub(super) fn allocate(&mut self, target: Option<&NotifyTarget>) -> SlotAllocation<H> {
        self.anon_seq = self.anon_seq.wrapping_add(1);
        let key = slot_key_for(target, self.anon_seq);
        let hub_id = target.map(|t| t.hub_id.clone());

        let slot_idx = self
            .entries
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|entry| entry.key == key))
            .or_else(|| self.entries.iter().position(Option::is_none))
            .unwrap_or_else(|| self.lru_index());

        self.next_gen = self.next_gen.wrapping_add(1);
        self.clock = self.clock.wrapping_add(1);
        let generation = self.next_gen;
        let displaced_handle = self.entries[slot_idx]
            .replace(SlotEntry {
                key,
                hub_id,
                generation,
                last_used: self.clock,
                handle: None,
            })
            .and_then(|old| old.handle);

        SlotAllocation {
            slot_idx,
            notification_id: slot_notification_id(slot_idx),
            generation,
            displaced_handle,
        }
    }

    /// 将异步任务句柄挂接到指定槽位；若该代际已过期，则原样交还句柄以便立即取消。
    pub(super) fn attach_handle(
        &mut self,
        slot_idx: usize,
        generation: u64,
        handle: H,
    ) -> Option<H> {
        match self.entries.get_mut(slot_idx).and_then(Option::as_mut) {
            Some(entry) if entry.generation == generation => {
                entry.handle = Some(handle);
                None
            }
            _ => Some(handle),
        }
    }

    pub(super) fn is_current(&self, slot_idx: usize, generation: u64) -> bool {
        self.entries
            .get(slot_idx)
            .and_then(Option::as_ref)
            .is_some_and(|entry| entry.generation == generation)
    }

    pub(super) fn is_occupied(&self, slot_idx: usize) -> bool {
        self.entries.get(slot_idx).is_some_and(Option::is_some)
    }

    /// 仅在代际仍匹配时释放槽位，防止陈旧任务误清后续复用同一槽位的新通知。
    pub(super) fn complete_if_current(&mut self, slot_idx: usize, generation: u64) -> bool {
        if !self.is_current(slot_idx, generation) {
            return false;
        }
        if let Some(slot) = self.entries.get_mut(slot_idx) {
            *slot = None;
        }
        true
    }

    /// 清理指定 Hub 的全部活跃槽位，返回需取消句柄与待移除的通知 ID。
    pub(super) fn clear_hub(&mut self, hub_id: &str) -> Vec<(usize, String, Option<H>)> {
        let mut cleared = Vec::new();
        for (idx, slot) in self.entries.iter_mut().enumerate() {
            if slot
                .as_ref()
                .and_then(|entry| entry.hub_id.as_deref())
                .is_some_and(|id| id == hub_id)
            {
                let handle = slot.take().and_then(|entry| entry.handle);
                cleared.push((idx, slot_notification_id(idx), handle));
            }
        }
        cleared
    }

    fn lru_index(&self) -> usize {
        self.entries
            .iter()
            .enumerate()
            .min_by_key(|(_, slot)| slot.as_ref().map_or(0, |entry| entry.last_used))
            .map_or(0, |(idx, _)| idx)
    }
}

pub(super) fn slot_notification_id(slot_idx: usize) -> String {
    format!("mesh-notify-{slot_idx}")
}

pub(super) fn thread_id_for(target: Option<&NotifyTarget>) -> String {
    match target {
        Some(t) => format!("mesh:{}", t.hub_id),
        None => "mesh:general".to_string(),
    }
}

/// 构造通知去重键：带独立请求 ID（审批/提问）的互不覆盖；同会话的完成/失败自动替换旧横幅。
pub(super) fn slot_key_for(target: Option<&NotifyTarget>, seq: u64) -> String {
    match target {
        Some(t) => match (t.session_id.as_deref(), t.request_id.as_deref()) {
            (Some(sid), Some(rid)) => format!("req:{}:{sid}:{rid}", t.hub_id),
            (None, Some(rid)) => format!("req:{}:{rid}", t.hub_id),
            (Some(sid), None) => format!("sess:{}:{sid}", t.hub_id),
            (None, None) => format!("hub:{}:{seq}", t.hub_id),
        },
        None => format!("plain:{seq}"),
    }
}

#[cfg(test)]
mod tests {
    use mesh_connector::notify::NotifyTargetKind;

    use super::*;

    fn target(hub: &str, session: Option<&str>, request: Option<&str>) -> NotifyTarget {
        NotifyTarget {
            hub_id: hub.into(),
            session_id: session.map(str::to_owned),
            kind: if request.is_some() {
                NotifyTargetKind::Approval
            } else {
                NotifyTargetKind::Done
            },
            turn_id: None,
            request_id: request.map(str::to_owned),
        }
    }

    #[test]
    fn slots_dedup_same_session_and_separate_distinct_requests() {
        let mut pool = NotificationSlots::<u64>::with_capacity(4);
        let sess = target("hub-1", Some("s1"), None);

        let a = pool.allocate(Some(&sess));
        assert!(a.displaced_handle.is_none());
        assert_eq!(pool.attach_handle(a.slot_idx, a.generation, 101), None);

        // 同一会话再次通知应复用槽位并交还旧任务句柄供取消，同时递增代际。
        let b = pool.allocate(Some(&sess));
        assert_eq!(b.slot_idx, a.slot_idx);
        assert_eq!(b.notification_id, a.notification_id);
        assert_eq!(b.displaced_handle, Some(101));
        assert!(!pool.is_current(a.slot_idx, a.generation));
        assert!(pool.is_current(b.slot_idx, b.generation));
        assert_eq!(pool.attach_handle(a.slot_idx, a.generation, 102), Some(102));
        assert!(!pool.complete_if_current(a.slot_idx, a.generation));
        assert!(pool.is_current(b.slot_idx, b.generation));

        // 同一会话内两条不同审批请求必须占用不同槽位，互不覆盖。
        let r1 = pool.allocate(Some(&target("hub-1", Some("s1"), Some("req-1"))));
        let r2 = pool.allocate(Some(&target("hub-1", Some("s1"), Some("req-2"))));
        assert_ne!(r1.slot_idx, b.slot_idx);
        assert_ne!(r1.slot_idx, r2.slot_idx);
        assert_eq!(thread_id_for(Some(&sess)), "mesh:hub-1");
        assert_eq!(thread_id_for(None), "mesh:general");
        assert_eq!(slot_key_for(None, 7), "plain:7");
    }

    #[test]
    fn slots_evict_lru_and_bound_ids_strictly() {
        // 默认槽位池应提供固定有界容量（64），避免通知 ID 无限扩张。
        let mut default_pool = NotificationSlots::<u64>::default();
        for i in 0..MAX_ACTIVE_NOTIFICATIONS {
            let alloc = default_pool.allocate(None);
            assert_eq!(alloc.slot_idx, i);
        }
        let wrapped = default_pool.allocate(None);
        assert_eq!(wrapped.slot_idx, 0);

        let mut pool = NotificationSlots::<u64>::with_capacity(2);
        let t1 = target("hub-1", Some("s1"), None);
        let t2 = target("hub-1", Some("s2"), None);
        let t3 = target("hub-1", Some("s3"), None);

        let a = pool.allocate(Some(&t1));
        assert_eq!(pool.attach_handle(a.slot_idx, a.generation, 1), None);
        let b = pool.allocate(Some(&t2));
        assert_eq!(pool.attach_handle(b.slot_idx, b.generation, 2), None);
        // 刷新 t1 使其成为最近使用，淘汰目标应转向最久未用的 t2。
        let a2 = pool.allocate(Some(&t1));
        assert_eq!(a2.displaced_handle, Some(1));
        assert_eq!(pool.attach_handle(a2.slot_idx, a2.generation, 3), None);

        let c = pool.allocate(Some(&t3));
        assert_eq!(c.slot_idx, b.slot_idx);
        assert_eq!(c.displaced_handle, Some(2));
        assert!(pool.is_current(a2.slot_idx, a2.generation));
        assert!(pool.complete_if_current(c.slot_idx, c.generation));
        assert!(!pool.is_occupied(c.slot_idx));
    }

    #[test]
    fn clear_hub_only_releases_matching_hub_slots() {
        let mut pool = NotificationSlots::<u64>::with_capacity(4);
        let a = pool.allocate(Some(&target("hub-1", Some("s1"), None)));
        assert_eq!(pool.attach_handle(a.slot_idx, a.generation, 11), None);
        let b = pool.allocate(Some(&target("hub-2", Some("s2"), None)));
        assert_eq!(pool.attach_handle(b.slot_idx, b.generation, 22), None);
        let c = pool.allocate(None);
        assert_eq!(pool.attach_handle(c.slot_idx, c.generation, 33), None);

        let cleared = pool.clear_hub("hub-1");
        assert_eq!(cleared, vec![(a.slot_idx, a.notification_id, Some(11))]);
        assert!(!pool.is_occupied(a.slot_idx));
        assert!(pool.is_current(b.slot_idx, b.generation));
        assert!(pool.is_current(c.slot_idx, c.generation));
    }
}
