//! 同一 `target_id` 上活跃/待附着实况流的引用计数租约，防止旧流退出时打断同页新流或其他端流。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

pub(in crate::workspace) struct TargetStreamLease {
    counts: Arc<StdMutex<HashMap<String, usize>>>,
    target_id: String,
    released: bool,
}

impl TargetStreamLease {
    pub(in crate::workspace) fn acquire(
        counts: &Arc<StdMutex<HashMap<String, usize>>>,
        target_id: &str,
    ) -> Self {
        let mut map = crate::util::lock_unpoisoned(counts);
        *map.entry(target_id.to_owned()).or_insert(0) += 1;
        Self {
            counts: Arc::clone(counts),
            target_id: target_id.to_owned(),
            released: false,
        }
    }

    pub(super) fn is_only_holder(&self) -> bool {
        if self.released {
            return false;
        }
        let map = crate::util::lock_unpoisoned(&self.counts);
        matches!(map.get(&self.target_id), Some(&count) if count == 1)
    }

    pub(super) fn release_and_is_last(&mut self) -> bool {
        if self.released {
            return false;
        }
        self.released = true;
        let mut map = crate::util::lock_unpoisoned(&self.counts);
        match map.get_mut(&self.target_id) {
            Some(count) if *count > 1 => {
                *count -= 1;
                false
            }
            _ => {
                map.remove(&self.target_id);
                true
            }
        }
    }
}

impl Drop for TargetStreamLease {
    fn drop(&mut self) {
        let _ = self.release_and_is_last();
    }
}
