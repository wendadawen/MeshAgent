//! 全文搜索后台索引工作器的脏状态与暂停/停止标志（以代际号保证失败不丢重试标记）。

use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;

#[derive(Default)]
struct DirtyState {
    needs_backfill_reset: bool,
    needs_inprocess_rescan: bool,
    events_dropped: bool,
    reset_epoch: u64,
    rescan_epoch: u64,
    events_epoch: u64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct RescanSnapshot {
    pub(super) rescan_epoch: u64,
    pub(super) events_epoch: Option<u64>,
    pub(super) reset_epoch: Option<u64>,
}

pub(super) struct WorkerFlags {
    pub(super) stop_backfill: AtomicBool,
    pub(super) paused_for_compact: AtomicBool,
    dirty: StdMutex<DirtyState>,
}

impl WorkerFlags {
    pub(super) fn new(stopped: bool) -> Self {
        Self {
            stop_backfill: AtomicBool::new(stopped),
            paused_for_compact: AtomicBool::new(false),
            dirty: StdMutex::new(DirtyState::default()),
        }
    }

    pub(super) fn mark_reset_needed(&self) {
        let mut s = crate::util::lock_unpoisoned(&self.dirty);
        s.reset_epoch = s.reset_epoch.wrapping_add(1);
        s.needs_backfill_reset = true;
    }

    pub(super) fn mark_meta_dirty(&self) {
        let mut s = crate::util::lock_unpoisoned(&self.dirty);
        s.rescan_epoch = s.rescan_epoch.wrapping_add(1);
        s.reset_epoch = s.reset_epoch.wrapping_add(1);
        s.needs_inprocess_rescan = true;
        s.needs_backfill_reset = true;
    }

    /// 标记事件索引丢失或失败；返回是否为首次从未置位变为置位（用于限流告警）。
    pub(super) fn mark_events_dirty(&self) -> bool {
        let mut s = crate::util::lock_unpoisoned(&self.dirty);
        let first_reset = !s.needs_backfill_reset;
        s.events_epoch = s.events_epoch.wrapping_add(1);
        s.rescan_epoch = s.rescan_epoch.wrapping_add(1);
        s.reset_epoch = s.reset_epoch.wrapping_add(1);
        s.events_dropped = true;
        s.needs_inprocess_rescan = true;
        s.needs_backfill_reset = true;
        first_reset
    }

    pub(super) fn mark_queue_dropped(&self, is_event: bool) -> bool {
        if is_event {
            return self.mark_events_dirty();
        }
        let mut s = crate::util::lock_unpoisoned(&self.dirty);
        let first_reset = !s.needs_backfill_reset;
        s.rescan_epoch = s.rescan_epoch.wrapping_add(1);
        s.reset_epoch = s.reset_epoch.wrapping_add(1);
        s.needs_inprocess_rescan = true;
        s.needs_backfill_reset = true;
        first_reset
    }

    pub(super) fn needs_backfill_reset(&self) -> bool {
        crate::util::lock_unpoisoned(&self.dirty).needs_backfill_reset
    }

    pub(super) fn needs_inprocess_rescan(&self) -> bool {
        crate::util::lock_unpoisoned(&self.dirty).needs_inprocess_rescan
    }

    pub(super) fn events_dropped(&self) -> bool {
        crate::util::lock_unpoisoned(&self.dirty).events_dropped
    }

    pub(super) fn has_any_dirty(&self) -> bool {
        let s = crate::util::lock_unpoisoned(&self.dirty);
        s.needs_backfill_reset || s.needs_inprocess_rescan || s.events_dropped
    }

    pub(super) fn snapshot_reset(&self) -> Option<u64> {
        let s = crate::util::lock_unpoisoned(&self.dirty);
        s.needs_backfill_reset.then_some(s.reset_epoch)
    }

    pub(super) fn clear_reset_if(&self, epoch: u64) {
        let mut s = crate::util::lock_unpoisoned(&self.dirty);
        if s.reset_epoch == epoch {
            s.needs_backfill_reset = false;
        }
    }

    pub(super) fn snapshot_rescan(&self) -> Option<RescanSnapshot> {
        let s = crate::util::lock_unpoisoned(&self.dirty);
        s.needs_inprocess_rescan.then_some(RescanSnapshot {
            rescan_epoch: s.rescan_epoch,
            events_epoch: s.events_dropped.then_some(s.events_epoch),
            reset_epoch: s.needs_backfill_reset.then_some(s.reset_epoch),
        })
    }

    pub(super) fn clear_rescan_meta_if(&self, snap: RescanSnapshot) {
        let mut s = crate::util::lock_unpoisoned(&self.dirty);
        if !s.events_dropped && s.rescan_epoch == snap.rescan_epoch {
            s.needs_inprocess_rescan = false;
        }
    }

    pub(super) fn rescan_snapshot_matches(&self, snap: RescanSnapshot) -> bool {
        let s = crate::util::lock_unpoisoned(&self.dirty);
        let events_ok = match snap.events_epoch {
            Some(ep) => s.events_epoch == ep,
            None => !s.events_dropped,
        };
        let reset_ok = match snap.reset_epoch {
            Some(ep) => s.reset_epoch == ep,
            None => !s.needs_backfill_reset,
        };
        events_ok && reset_ok && s.rescan_epoch == snap.rescan_epoch
    }

    pub(super) fn clear_after_rescan_done(&self, snap: RescanSnapshot) {
        let mut s = crate::util::lock_unpoisoned(&self.dirty);
        if let Some(ep) = snap.events_epoch
            && s.events_epoch == ep
        {
            s.events_dropped = false;
        }
        if !s.events_dropped && s.rescan_epoch == snap.rescan_epoch {
            s.needs_inprocess_rescan = false;
        }
        if let Some(ep) = snap.reset_epoch
            && s.reset_epoch == ep
        {
            s.needs_backfill_reset = false;
        }
    }
}
