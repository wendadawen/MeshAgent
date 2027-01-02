//! 后台任务保留策略与快照裁剪辅助。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};

use mesh_protocol::{BgTaskKind, BgTaskStatus};

use super::store::{
    MAX_PERSISTED_LOG_BYTES, MAX_SNAPSHOT_BYTES, PersistedTask, SNAPSHOT_VERSION, SessionSnapshot,
};
use super::task::{
    MAX_FINISHED_PER_SESSION, MAX_PENDING_WAKE_PER_SESSION, MAX_RUNNING_PER_SESSION, ManagedTask,
    SessionTasks,
};
use crate::workspace::traits::WorkspaceError;

/// 单条命令/定时唤醒 JSON 转义后的字节上限（64 KiB 正文 + 2 字节引号），确保单会话满配额元数据恒低于 4 MiB。
const MAX_TASK_TEXT_JSON_BYTES: usize = 64 * 1024 + 2;

pub(super) fn check_text_limit(text: &str) -> Result<(), WorkspaceError> {
    let encoded_len = serde_json::to_vec(text)
        .map(|v| v.len())
        .unwrap_or(usize::MAX);
    if encoded_len > MAX_TASK_TEXT_JSON_BYTES {
        return Err(WorkspaceError::InvalidPath(
            "后台命令或定时唤醒内容（含 JSON 转义）不得超过 64 KiB".into(),
        ));
    }
    Ok(())
}

/// 按会话追踪在途 `spawn_command` 预留名额，防止并发突破上限前多起外部 Shell。
#[derive(Default)]
pub(super) struct SpawnReservations {
    counts: Arc<StdMutex<HashMap<String, (usize, usize)>>>,
}

impl SpawnReservations {
    pub(super) fn count(&self, session_id: &str) -> usize {
        crate::util::lock_unpoisoned(&self.counts)
            .get(session_id)
            .map_or(0, |n| n.0)
    }

    pub(super) fn total_count(&self) -> usize {
        crate::util::lock_unpoisoned(&self.counts)
            .values()
            .map(|n| n.0)
            .sum()
    }

    pub(super) fn active_session_ids(&self) -> HashSet<String> {
        crate::util::lock_unpoisoned(&self.counts)
            .iter()
            .filter(|&(_, &count)| count.0 > 0)
            .map(|(sid, _)| sid.clone())
            .collect()
    }

    pub(super) fn wakes(&self, session_id: &str) -> usize {
        crate::util::lock_unpoisoned(&self.counts)
            .get(session_id)
            .map_or(0, |n| n.1)
    }

    pub(super) fn reserve(&self, session_id: &str, notify: bool) -> SpawnSlotGuard {
        let mut map = crate::util::lock_unpoisoned(&self.counts);
        let counts = map.entry(session_id.to_owned()).or_default();
        counts.0 += 1;
        counts.1 += usize::from(notify);
        SpawnSlotGuard {
            counts: Arc::clone(&self.counts),
            session_id: session_id.to_owned(),
            active: true,
            notify,
        }
    }
}

/// 在途启动名额 RAII 守卫：成功入表时显式释放，失败或取消时 Drop 自动归还。
pub(super) struct SpawnSlotGuard {
    counts: Arc<StdMutex<HashMap<String, (usize, usize)>>>,
    session_id: String,
    active: bool,
    notify: bool,
}

impl SpawnSlotGuard {
    pub(super) fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut map = crate::util::lock_unpoisoned(&self.counts);
        if let Some(slot) = map.get_mut(&self.session_id) {
            slot.0 -= 1;
            slot.1 -= usize::from(self.notify);
            if slot.0 == 0 {
                map.remove(&self.session_id);
            }
        }
    }
}

impl Drop for SpawnSlotGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

pub(super) fn check_capacity_locked(
    tasks: &HashMap<String, SessionTasks>,
    session_id: &str,
    reserved_running: usize,
    reserved_wakes: usize,
    notify: bool,
) -> Result<(), WorkspaceError> {
    let running = tasks
        .get(session_id)
        .map_or(0, |b| b.items.iter().filter(|t| t.is_running()).count());
    if running.saturating_add(reserved_running) >= MAX_RUNNING_PER_SESSION {
        return Err(WorkspaceError::InvalidPath(format!(
            "单会话最多同时运行 {MAX_RUNNING_PER_SESSION} 个后台任务"
        )));
    }
    let pending_wake = tasks.get(session_id).map_or(0, |b| {
        b.items.iter().filter(|t| t.needs_wake_slot()).count()
    });
    if notify && pending_wake + reserved_wakes >= MAX_PENDING_WAKE_PER_SESSION {
        return Err(WorkspaceError::InvalidPath(format!(
            "单会话待投递唤醒积压已达上限（{MAX_PENDING_WAKE_PER_SESSION}）"
        )));
    }
    Ok(())
}

pub(super) enum Retention {
    Running(i64),
    Pending,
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
        Retention::Pending
    } else {
        Retention::Finished(finished.unwrap_or(started))
    }
}

/// 按 `(时间, 位置)` 裁剪超额记录并保持剩余项原有相对顺序。
/// - 运行中任务默认全保留；指定 `max_running` 时按开始时刻保留最新项。
/// - 未确认唤醒已在准入时预留，全部保留。
/// - 已结束任务按完成时刻（缺省回退开始时刻）保留最近 `max_finished` 项。
pub(super) fn retain_recent<T>(
    items: &mut Vec<T>,
    max_running: Option<usize>,
    max_finished: usize,
    mut key_of: impl FnMut(&T) -> Retention,
) {
    let mut running = Vec::new();
    let mut pending = 0;
    let mut finished = Vec::new();
    let mut keep = vec![false; items.len()];
    for (idx, item) in items.iter().enumerate() {
        match key_of(item) {
            Retention::Running(ts) => running.push((ts, idx)),
            Retention::Pending => {
                keep[idx] = true;
                pending += 1;
            }
            Retention::Finished(ts) => finished.push((ts, idx)),
        }
    }
    let history_slots = max_finished.saturating_sub(pending);
    mark_recent(&mut keep, running, max_running);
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

pub(super) struct SnapshotUpdate<'a> {
    pub(super) status: BgTaskStatus,
    pub(super) exit_code: Option<i32>,
    pub(super) finished_at: i64,
    pub(super) wake_pending: Option<String>,
    pub(super) log_note: Option<&'a str>,
}

pub(super) fn build_updated_snapshot(
    session_id: &str,
    bucket: &SessionTasks,
    target: &Arc<ManagedTask>,
    update: SnapshotUpdate<'_>,
) -> SessionSnapshot {
    let mut tasks = Vec::with_capacity(bucket.items.len());
    let mut updated_target = None;
    for item in &bucket.items {
        let mut rec = item.to_persisted();
        if Arc::ptr_eq(item, target) {
            rec.status = update.status;
            if update.status != BgTaskStatus::Running {
                rec.pid = None;
                rec.pid_start = None;
            }
            rec.wake_pending = update.wake_pending.clone();
            rec.exit_code = update.exit_code;
            rec.finished_at = Some(update.finished_at);
            if let Some(line) = update.log_note {
                if !rec.log.is_empty() && !rec.log.ends_with('\n') {
                    rec.log.push('\n');
                }
                rec.log.push_str(line);
                if !line.ends_with('\n') {
                    rec.log.push('\n');
                }
                let (tail, truncated) =
                    crate::util::truncate_utf8_tail(&rec.log, MAX_PERSISTED_LOG_BYTES);
                if truncated {
                    rec.log = tail.to_owned();
                    rec.log_truncated = true;
                }
            }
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
    compact_timer_wakes_if_oversized(&mut tasks);
    SessionSnapshot {
        version: SNAPSHOT_VERSION,
        session_id: session_id.to_owned(),
        tasks,
    }
}

/// 当整份会话快照超出 4 MiB 时，剥离定时器 `wake_pending` 中与 `command` 重复的正文尾巴，
/// 仅保留头部标记行；重启恢复时按 `command` 无损还原（BUG-037）。
pub(super) fn compact_timer_wakes_if_oversized(tasks: &mut [PersistedTask]) {
    let encoded_len = serde_json::to_vec(tasks)
        .map(|v| v.len())
        .unwrap_or(usize::MAX);
    // 预留外层 SessionSnapshot JSON 包装开销。
    if encoded_len <= MAX_SNAPSHOT_BYTES.saturating_sub(1024) {
        return;
    }
    for rec in tasks.iter_mut() {
        if rec.kind != BgTaskKind::Timer || rec.command.is_empty() {
            continue;
        }
        let Some(pending) = rec.wake_pending.as_deref() else {
            continue;
        };
        let suffix = format!("\n{}", rec.command);
        if let Some(header) = pending.strip_suffix(&suffix) {
            rec.wake_pending = Some(header.to_owned());
        }
    }
}

/// 从紧凑头部恢复定时器完整唤醒文案（若已包含正文则原样返回）。
pub(super) fn expand_timer_wake_pending(
    kind: BgTaskKind,
    command: &str,
    wake_pending: Option<String>,
) -> Option<String> {
    let pending = wake_pending?;
    if kind == BgTaskKind::Timer
        && !command.is_empty()
        && pending.ends_with('：')
        && !pending.ends_with(&format!("\n{command}"))
    {
        return Some(format!("{pending}\n{command}"));
    }
    Some(pending)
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
