//! 单个托管后台任务状态机、会话任务桶与有界快照辅助。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use chrono::Utc;
use mesh_protocol::{BgTaskInfo, BgTaskKind, BgTaskStatus};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::workspace::bg_tasks::store::{
    MAX_PERSISTED_LOG_BYTES, PersistedTask, SNAPSHOT_VERSION, SessionSnapshot,
};
use crate::workspace::bg_util::{LogBuf, clean_name, format_elapsed, short_task_id};
use crate::workspace::traits::WorkspaceError;

pub(super) const MAX_RUNNING_PER_SESSION: usize = 16;
pub(super) const MAX_FINISHED_PER_SESSION: usize = 20;
const WAKE_TAIL_CHARS: usize = 3_000;

pub(super) struct TaskState {
    pub(super) status: BgTaskStatus,
    pub(super) pid: Option<u32>,
    pub(super) exit_code: Option<i32>,
    pub(super) finished_at: Option<i64>,
    pub(super) log: LogBuf,
}

pub(super) struct ManagedTask {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) kind: BgTaskKind,
    pub(super) command: String,
    pub(super) started_at: i64,
    pub(super) fire_at: Option<i64>,
    pub(super) state: StdMutex<TaskState>,
    pub(super) cancel: watch::Sender<bool>,
}

impl ManagedTask {
    pub(super) fn new(
        kind: BgTaskKind,
        name: Option<String>,
        command: String,
        pid: Option<u32>,
        delay: Option<Duration>,
    ) -> (Arc<Self>, watch::Receiver<bool>) {
        let prefix = match kind {
            BgTaskKind::Command => "bg",
            BgTaskKind::Timer => "tmr",
        };
        let started_at = Utc::now().timestamp_millis();
        let fire_at = delay
            .map(|d| started_at.saturating_add(i64::try_from(d.as_millis()).unwrap_or(i64::MAX)));
        let (cancel, cancel_rx) = watch::channel(false);
        let task = Arc::new(Self {
            id: short_task_id(prefix),
            name: clean_name(name, &command),
            kind,
            command,
            started_at,
            fire_at,
            state: StdMutex::new(TaskState {
                status: BgTaskStatus::Running,
                pid,
                exit_code: None,
                finished_at: None,
                log: LogBuf::default(),
            }),
            cancel,
        });
        (task, cancel_rx)
    }

    pub(super) fn from_persisted(
        record: PersistedTask,
        extra_log_line: Option<&str>,
    ) -> (Arc<Self>, watch::Receiver<bool>) {
        let mut log = LogBuf::from_persisted(&record.log, record.log_truncated);
        if let Some(line) = extra_log_line {
            log.append_line(line);
        }
        let (cancel, cancel_rx) = watch::channel(record.status != BgTaskStatus::Running);
        let task = Arc::new(Self {
            id: record.id,
            name: record.name,
            kind: record.kind,
            command: record.command,
            started_at: record.started_at,
            fire_at: record.fire_at,
            state: StdMutex::new(TaskState {
                status: record.status,
                pid: record.pid,
                exit_code: record.exit_code,
                finished_at: record.finished_at,
                log,
            }),
            cancel,
        });
        (task, cancel_rx)
    }

    pub(super) fn to_persisted(&self) -> PersistedTask {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (log, log_truncated) = guard.log.persisted_tail(MAX_PERSISTED_LOG_BYTES);
        PersistedTask {
            id: self.id.clone(),
            name: self.name.clone(),
            kind: self.kind,
            command: self.command.clone(),
            status: guard.status,
            pid: guard.pid,
            exit_code: guard.exit_code,
            started_at: self.started_at,
            finished_at: guard.finished_at,
            fire_at: self.fire_at,
            log,
            log_truncated,
        }
    }

    pub(super) fn is_running(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.status == BgTaskStatus::Running
    }

    pub(super) fn retention_key(&self) -> (bool, i64) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let is_running = guard.status == BgTaskStatus::Running;
        let ts = if is_running {
            self.started_at
        } else {
            guard.finished_at.unwrap_or(self.started_at)
        };
        (is_running, ts)
    }

    /// 原子地从运行态迁移到唯一终态；若已进入终态则保持原状并返回 false。
    pub(super) fn finish(
        &self,
        status: BgTaskStatus,
        exit_code: Option<i32>,
        finished_at: i64,
    ) -> bool {
        self.finish_with_note(status, exit_code, finished_at, None)
    }

    pub(super) fn finish_with_note(
        &self,
        status: BgTaskStatus,
        exit_code: Option<i32>,
        finished_at: i64,
        note: Option<&str>,
    ) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.status != BgTaskStatus::Running {
            return false;
        }
        guard.status = status;
        guard.exit_code = exit_code;
        guard.finished_at = Some(finished_at);
        if let Some(line) = note {
            guard.log.append_line(line);
        }
        true
    }

    /// 取消仍在运行中的任务并发送不可丢失的取消信号；已结束任务不反转状态。
    pub(super) fn cancel_running(&self, finished_at: i64) -> bool {
        let transitioned = self.finish(BgTaskStatus::Stopped, None, finished_at);
        if transitioned {
            self.cancel.send_replace(true);
        }
        transitioned
    }

    pub(super) fn tail_log(&self, max_chars: usize) -> String {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.log.text_and_truncated(max_chars).0
    }

    pub(super) fn snapshot(&self) -> BgTaskInfo {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        BgTaskInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            kind: self.kind,
            command: self.command.clone(),
            status: guard.status,
            pid: guard.pid,
            exit_code: guard.exit_code,
            started_at: self.started_at,
            finished_at: guard.finished_at,
            fire_at: self.fire_at,
            log_preview: guard.log.preview(),
        }
    }

    pub(super) fn format_command_wake(
        &self,
        final_status: BgTaskStatus,
        exit_code: Option<i32>,
        finished_at: i64,
    ) -> String {
        let tail_log = self.tail_log(WAKE_TAIL_CHARS);
        let dur = format_elapsed(finished_at.saturating_sub(self.started_at));
        let state_text = if final_status == BgTaskStatus::Completed {
            "成功"
        } else {
            "失败"
        };
        let code_text = exit_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "未知".into());
        let mut msg = format!(
            "[后台任务完成] 「{}」（task_id: {}），状态：{}（退出码 {}），耗时 {}。",
            self.name, self.id, state_text, code_text, dur
        );
        let trimmed_tail = tail_log.trim();
        if !trimmed_tail.is_empty() {
            msg.push_str("\n最近输出：\n```\n");
            msg.push_str(trimmed_tail);
            msg.push_str("\n```");
        }
        msg
    }
}

/// 按会话隔离的弱引用异步互斥锁表（所有持有者释放后自动回收，不留永久墓碑）。
#[derive(Default)]
pub(super) struct SessionLockMap {
    locks: StdMutex<HashMap<String, Weak<Mutex<()>>>>,
}

impl SessionLockMap {
    pub(super) fn get_or_create(&self, session_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = locks.get(session_id).and_then(Weak::upgrade) {
            return existing;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(session_id.to_owned(), Arc::downgrade(&lock));
        lock
    }

    pub(super) fn get_existing(&self, session_id: &str) -> Option<Arc<Mutex<()>>> {
        self.locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .and_then(Weak::upgrade)
    }
}

pub(super) struct SessionTasks {
    pub(super) items: Vec<Arc<ManagedTask>>,
    /// 按会话隔离的唤醒闸门：避免在全局任务表锁下执行外部回调，同时保证归档等待在途唤醒完成。
    pub(super) wake_gate: Arc<Mutex<()>>,
}

impl SessionTasks {
    pub(super) fn new(wake_gate: Arc<Mutex<()>>) -> Self {
        Self {
            items: Vec::new(),
            wake_gate,
        }
    }
}

pub(super) async fn take_and_cancel_session(
    tasks: &Mutex<HashMap<String, SessionTasks>>,
    session_id: &str,
) -> Option<Arc<Mutex<()>>> {
    let mut guard = tasks.lock().await;
    guard.remove(session_id).map(|bucket| {
        let now = Utc::now().timestamp_millis();
        for task in bucket.items {
            task.cancel_running(now);
        }
        bucket.wake_gate
    })
}

pub(super) fn check_capacity_locked(
    tasks: &HashMap<String, SessionTasks>,
    session_id: &str,
) -> Result<(), WorkspaceError> {
    let running = tasks
        .get(session_id)
        .map(|bucket| bucket.items.iter().filter(|t| t.is_running()).count())
        .unwrap_or(0);
    if running >= MAX_RUNNING_PER_SESSION {
        return Err(WorkspaceError::InvalidPath(format!(
            "单会话最多同时运行 {MAX_RUNNING_PER_SESSION} 个后台任务"
        )));
    }
    Ok(())
}

/// 按 `(时间, 位置)` 裁剪超额记录并保持剩余项原有相对顺序。
/// - 运行中任务默认全保留；指定 `max_running` 时按开始时刻保留最新项。
/// - 已结束任务按完成时刻（缺省回退开始时刻）保留最近 `max_finished` 项。
pub(super) fn retain_recent<T>(
    items: &mut Vec<T>,
    max_running: Option<usize>,
    max_finished: usize,
    mut key_of: impl FnMut(&T) -> (bool, i64),
) {
    let mut running = Vec::new();
    let mut finished = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let (is_run, ts) = key_of(item);
        if is_run {
            running.push((ts, idx));
        } else {
            finished.push((ts, idx));
        }
    }
    let mut keep = vec![false; items.len()];
    mark_recent(&mut keep, running, max_running);
    mark_recent(&mut keep, finished, Some(max_finished));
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
) -> SessionSnapshot {
    let mut tasks = Vec::with_capacity(bucket.items.len());
    let mut updated_target = None;
    for item in &bucket.items {
        let mut rec = item.to_persisted();
        if Arc::ptr_eq(item, target) {
            rec.status = status;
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
        let is_run = rec.status == BgTaskStatus::Running;
        let ts = if is_run {
            rec.started_at
        } else {
            rec.finished_at.unwrap_or(rec.started_at)
        };
        (is_run, ts)
    });
}

pub(super) enum CommandOutcome {
    Cancelled,
    Shutdown,
    Exited(std::io::Result<std::process::ExitStatus>),
}

pub(super) enum TimerOutcome {
    Cancelled,
    Shutdown,
    Fired,
}

pub(super) async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&cancelled| cancelled).await;
}

pub(super) fn spawn_log_pump<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    task: Arc<ManagedTask>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let mut guard = task.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.log.append(&buf[..n]);
        }
    })
}
