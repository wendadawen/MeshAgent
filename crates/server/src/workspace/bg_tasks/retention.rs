//! 后台任务保留策略与快照裁剪辅助。

use std::collections::HashMap;
use std::sync::Arc;

use mesh_protocol::BgTaskStatus;

use super::store::{PersistedTask, SNAPSHOT_VERSION, SessionSnapshot};
use super::task::{
    MAX_FINISHED_PER_SESSION, MAX_PENDING_WAKE_PER_SESSION, ManagedTask, SessionTasks,
};

pub(super) enum Retention {
    Running(i64),
    Pending(i64),
    Finished(i64),
}

pub(super) fn retention(
    status: BgTaskStatus,
    started: i64,
    finished: Option<i64>,
    pending: bool,
) -> Retention {
    if status == BgTaskStatus::Running {
        Retention::Running(started)
    } else if pending {
        Retention::Pending(finished.unwrap_or(started))
    } else {
        Retention::Finished(finished.unwrap_or(started))
    }
}

/// 按 `(时间, 位置)` 裁剪超额记录并保持剩余项原有相对顺序。
/// - 运行中任务默认全保留；指定 `max_running` 时按开始时刻保留最新项。
/// - 未确认唤醒最多保留最近 `MAX_PENDING_WAKE_PER_SESSION` 项，防止回调异常时无限积压。
/// - 已结束任务按完成时刻（缺省回退开始时刻）保留最近 `max_finished` 项。
pub(super) fn retain_recent<T>(
    items: &mut Vec<T>,
    max_running: Option<usize>,
    max_finished: usize,
    mut key_of: impl FnMut(&T) -> Retention,
) {
    let mut running = Vec::new();
    let mut pending = Vec::new();
    let mut finished = Vec::new();
    let mut keep = vec![false; items.len()];
    for (idx, item) in items.iter().enumerate() {
        match key_of(item) {
            Retention::Running(ts) => running.push((ts, idx)),
            Retention::Pending(ts) => pending.push((ts, idx)),
            Retention::Finished(ts) => finished.push((ts, idx)),
        }
    }
    let kept_pending = pending.len().min(MAX_PENDING_WAKE_PER_SESSION);
    let history_slots = max_finished.saturating_sub(kept_pending);
    mark_recent(&mut keep, running, max_running);
    mark_recent(&mut keep, pending, Some(MAX_PENDING_WAKE_PER_SESSION));
    mark_recent(&mut keep, finished, Some(history_slots));
    let mut mask = keep.into_iter();
    items.retain(|_| mask.next().unwrap_or(false));
}

fn mark_recent(keep: &mut [bool], mut entries: Vec<(i64, usize)>, limit: Option<usize>) {
    if let Some(cap) = limit
        && entries.len() > cap
    {
        entries.sort_unstable_by(|a, b| b.cmp(a));
        entries.truncate(cap);
    }
    for (_, idx) in entries {
        if let Some(slot) = keep.get_mut(idx) {
            *slot = true;
        }
    }
}

pub(super) fn build_updated_snapshot(
    session_id: &str,
    bucket: &SessionTasks,
    target: &Arc<ManagedTask>,
    status: BgTaskStatus,
    exit_code: Option<i32>,
    finished_at: i64,
    wake_pending: Option<String>,
) -> SessionSnapshot {
    let mut tasks = Vec::with_capacity(bucket.items.len());
    let mut updated_target = None;
    for item in &bucket.items {
        let mut rec = item.to_persisted();
        if Arc::ptr_eq(item, target) {
            rec.status = status;
            rec.wake_pending = wake_pending.clone();
            rec.exit_code = exit_code;
            rec.finished_at = Some(finished_at);
            updated_target = Some(rec);
        } else {
            tasks.push(rec);
        }
    }
    // 将刚结束的目标任务移至末尾，与内存提交顺序一致，确保同毫秒完成时稳定保留最新结果。
    if let Some(rec) = updated_target {
        tasks.push(rec);
    }
    prune_persisted_tasks(&mut tasks);
    SessionSnapshot {
        version: SNAPSHOT_VERSION,
        session_id: session_id.to_owned(),
        tasks,
    }
}

/// 按完成时刻裁剪已结束历史；提供 `promoted` 时先将其移至末尾，与落盘顺序保持一致。
pub(super) fn prune_finished_locked(
    tasks: &mut HashMap<String, SessionTasks>,
    session_id: &str,
    promoted: Option<&Arc<ManagedTask>>,
) {
    let Some(bucket) = tasks.get_mut(session_id) else {
        return;
    };
    if let Some(target) = promoted
        && let Some(pos) = bucket.items.iter().position(|t| Arc::ptr_eq(t, target))
    {
        let item = bucket.items.remove(pos);
        bucket.items.push(item);
    }
    retain_recent(&mut bucket.items, None, MAX_FINISHED_PER_SESSION, |t| {
        t.retention_key()
    });
}

pub(super) fn prune_persisted_tasks(tasks: &mut Vec<PersistedTask>) {
    retain_recent(tasks, None, MAX_FINISHED_PER_SESSION, |rec| {
        retention(
            rec.status,
            rec.started_at,
            rec.finished_at,
            rec.wake_pending.is_some(),
        )
    });
}
