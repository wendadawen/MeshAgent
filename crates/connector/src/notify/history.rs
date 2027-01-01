//! 仅在应用私有目录保存已展示的定位 ID。冷启动载入一次，不恢复系统卡片。

use std::fs;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::{
    FIRST_NOTIFICATION_ID, MAX_VISIBLE_NOTIFICATIONS, NotifyTarget, SentEntry, SentTargetRing,
};

#[derive(Serialize, Deserialize)]
struct History {
    next_id: i32,
    targets: Vec<(i32, u64, NotifyTarget)>,
}

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl SentTargetRing {
    pub(in crate::notify) fn open(dir: &Path) -> Self {
        let path = dir.join("notification-targets.json");
        let mut ring = Self {
            path: Some(path.clone()),
            ..Self::default()
        };
        if let Ok(bytes) = fs::read(&path)
            && let Ok(saved) = serde_json::from_slice::<History>(&bytes)
            && saved.next_id >= FIRST_NOTIFICATION_ID
        {
            ring.next_id = saved.next_id;
            let current = now();
            for (id, expiry, target) in saved.targets.into_iter().take(MAX_VISIBLE_NOTIFICATIONS) {
                if id < FIRST_NOTIFICATION_ID || id == ring.next_id || expiry <= current {
                    continue;
                }
                let Some(target) = target.sanitize() else {
                    continue;
                };
                ring.entries.push_back(SentEntry {
                    id,
                    target,
                    visible: false,
                    is_summary: false,
                    summary_keys: Default::default(),
                    verified_seq: 0,
                    // 只给本次启动的点击留出插件挂载窗口。
                    expires_at: expiry.min(current + 120),
                });
            }
            ring.save();
        }
        ring
    }

    pub(in crate::notify) fn confirm_display(&mut self, id: i32) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.visible && e.id == id) {
            entry.expires_at = now() + 24 * 60 * 60;
            self.save();
        }
    }

    pub(super) fn save(&self) {
        let Some(path) = self.path.as_ref() else {
            return;
        };
        let targets = self
            .entries
            .iter()
            .filter(|e| e.visible && e.expires_at > 0)
            .map(|e| (e.id, e.expires_at, e.target.clone()))
            .collect();
        let history = History {
            next_id: self.next_id,
            targets,
        };
        let temp = path.with_extension("tmp");
        let write = || -> io::Result<()> {
            fs::write(&temp, serde_json::to_vec(&history)?)?;
            fs::rename(&temp, path)
        };
        if let Err(err) = write() {
            let _ = fs::remove_file(&temp);
            let _ = fs::remove_file(path);
            tracing::warn!(%err,"保存通知定位失败");
        }
    }
}
