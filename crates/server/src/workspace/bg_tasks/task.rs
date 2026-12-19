//! 单个托管后台任务状态机、会话任务桶与有界快照辅助。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use mesh_protocol::{BgTaskInfo, BgTaskKind, BgTaskStatus};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::workspace::bg_tasks::clock::now_ms;
use crate::workspace::bg_tasks::recovery::format_timer_wake_message;
use crate::workspace::bg_tasks::retention::{Retention, retention};
pub(super) use crate::workspace::bg_tasks::retention::{
    build_updated_snapshot, prune_finished_locked, prune_persisted_tasks, retain_recent,
};
use crate::workspace::bg_tasks::store::{MAX_PERSISTED_LOG_BYTES, PersistedTask};
use crate::workspace::bg_util::{LogBuf, clean_name, format_elapsed, short_task_id};
use crate::workspace::keep_awake::{KeepAwake, KeepAwakeGuard};
use crate::workspace::traits::WorkspaceError;

pub(super) const MAX_RUNNING_PER_SESSION: usize = 16;
pub(super) const MAX_FINISHED_PER_SESSION: usize = 20;
pub(super) const MAX_PENDING_WAKE_PER_SESSION: usize = 32;
const WAKE_TAIL_CHARS: usize = 3_000;

pub(super) struct TaskState {
    pub(super) status: BgTaskStatus,
    pub(super) pid: Option<u32>,
    pub(super) exit_code: Option<i32>,
    pub(super) finished_at: Option<i64>,
    pub(super) log: LogBuf,
    pub(super) wake_pending: Option<String>,
    // 停机仅让驱动退出；持久态和保留策略仍按 Running 处理。
    shutdown_exit: bool,
    // 运行期间持有防休眠租约；进入终态、停机或析构时自动释放。
    awake_guard: Option<KeepAwakeGuard>,
}

pub(super) struct ManagedTask {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) kind: BgTaskKind,
    pub(super) command: String,
    /// 命令进程组组长的启动标识，重启后据此核实 pid 未被复用（定时器与未取得标识时为空）。
    pub(super) pid_start: Option<String>,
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
        pid_start: Option<String>,
        delay: Option<Duration>,
    ) -> (Arc<Self>, watch::Receiver<bool>) {
        let prefix = match kind {
            BgTaskKind::Command => "bg",
            BgTaskKind::Timer => "tmr",
        };
        let started_at = now_ms();
        let fire_at = delay
            .map(|d| started_at.saturating_add(i64::try_from(d.as_millis()).unwrap_or(i64::MAX)));
        let (cancel, cancel_rx) = watch::channel(false);
        let task = Arc::new(Self {
            id: short_task_id(prefix),
            name: clean_name(name, &command),
            kind,
            command,
            pid_start,
            started_at,
            fire_at,
            state: StdMutex::new(TaskState {
                status: BgTaskStatus::Running,
                pid,
                exit_code: None,
                finished_at: None,
                log: LogBuf::default(),
                wake_pending: None,
                shutdown_exit: false,
                awake_guard: Some(KeepAwake::global().acquire()),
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
            pid_start: record.pid_start,
            started_at: record.started_at,
            fire_at: record.fire_at,
            state: StdMutex::new(TaskState {
                status: record.status,
                pid: record.pid,
                exit_code: record.exit_code,
                finished_at: record.finished_at,
                log,
                wake_pending: record.wake_pending,
                shutdown_exit: false,
                awake_guard: (record.status == BgTaskStatus::Running)
                    .then(|| KeepAwake::global().acquire()),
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
            pid_start: self.pid_start.clone(),
            exit_code: guard.exit_code,
            started_at: self.started_at,
            finished_at: guard.finished_at,
            fire_at: self.fire_at,
            log,
            log_truncated,
            wake_pending: guard.wake_pending.clone(),
        }
    }

    pub(super) fn is_running(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.status == BgTaskStatus::Running && !guard.shutdown_exit
    }

    pub(super) fn mark_shutdown(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.shutdown_exit = guard.status == BgTaskStatus::Running;
        let _ = guard.awake_guard.take();
    }

    pub(super) fn pending(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .wake_pending
            .clone()
    }

    pub(super) fn retention_key(&self) -> Retention {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        retention(
            guard.status,
            self.started_at,
            guard.finished_at,
            guard.wake_pending.is_some(),
        )
    }

    /// 原子地从运行态迁移到唯一终态；若已进入终态则保持原状并返回 false。
    pub(super) fn finish(
        &self,
        status: BgTaskStatus,
        exit_code: Option<i32>,
        finished_at: i64,
    ) -> bool {
        self.finish_with_note(status, exit_code, finished_at, None, None)
    }

    pub(super) fn finish_with_note(
        &self,
        status: BgTaskStatus,
        exit_code: Option<i32>,
        finished_at: i64,
        note: Option<&str>,
        wake_pending: Option<String>,
    ) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.status != BgTaskStatus::Running {
            return false;
        }
        guard.status = status;
        guard.wake_pending = wake_pending;
        guard.shutdown_exit = false;
        guard.exit_code = exit_code;
        guard.finished_at = Some(finished_at);
        let _ = guard.awake_guard.take();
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
            status: if guard.shutdown_exit {
                BgTaskStatus::Stopped
            } else {
                guard.status
            },
            pid: guard.pid,
            exit_code: guard.exit_code,
            started_at: self.started_at,
            finished_at: guard.finished_at,
            fire_at: self.fire_at,
        }
    }

    /// 终态对应的唤醒文案：命令按退出结果汇总最近输出，定时器按到点提示；无需唤醒时返回 `None`。
    pub(super) fn wake_message(&self, end: &TaskEnd, finished_at: i64) -> Option<String> {
        end.wake.then(|| match self.kind {
            BgTaskKind::Command => self.format_command_wake(end.status, end.exit_code, finished_at),
            BgTaskKind::Timer => format_timer_wake_message(&self.name, &self.id, &self.command),
        })
    }

    fn format_command_wake(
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
    commands: &mut Vec<Arc<ManagedTask>>,
) -> Option<Arc<Mutex<()>>> {
    let mut guard = tasks.lock().await;
    guard.remove(session_id).map(|bucket| {
        let now = now_ms();
        for task in bucket.items {
            task.cancel_running(now);
            if task.kind == BgTaskKind::Command {
                commands.push(task);
            }
        }
        bucket.wake_gate
    })
}

pub(super) fn check_capacity_locked(
    tasks: &HashMap<String, SessionTasks>,
    session_id: &str,
) -> Result<(), WorkspaceError> {
    let Some(bucket) = tasks.get(session_id) else {
        return Ok(());
    };
    let running = bucket.items.iter().filter(|t| t.is_running()).count();
    if running >= MAX_RUNNING_PER_SESSION {
        return Err(WorkspaceError::InvalidPath(format!(
            "单会话最多同时运行 {MAX_RUNNING_PER_SESSION} 个后台任务"
        )));
    }
    let pending_wake = bucket
        .items
        .iter()
        .filter(|t| !t.is_running() && t.pending().is_some())
        .count();
    if pending_wake >= MAX_PENDING_WAKE_PER_SESSION {
        return Err(WorkspaceError::InvalidPath(format!(
            "单会话待投递唤醒积压已达上限（{MAX_PENDING_WAKE_PER_SESSION}）"
        )));
    }
    Ok(())
}

/// 任务驱动协程收尾时的终态意图：目标状态、是否落盘覆盖、是否需要唤醒所属会话。
pub(super) struct TaskEnd {
    pub(super) status: BgTaskStatus,
    pub(super) exit_code: Option<i32>,
    /// 停机收尾不覆盖落盘的 Running 状态，交由下次启动核实。
    pub(super) persist: bool,
    pub(super) wake: bool,
}

impl TaskEnd {
    pub(super) fn from_command(outcome: CommandOutcome, notify_on_finish: bool) -> Self {
        let (status, exit_code, persist) = match outcome {
            CommandOutcome::Cancelled => (BgTaskStatus::Stopped, None, true),
            CommandOutcome::Shutdown => (BgTaskStatus::Stopped, None, false),
            CommandOutcome::Exited(Ok(st)) if st.success() => {
                (BgTaskStatus::Completed, st.code(), true)
            }
            CommandOutcome::Exited(Ok(st)) => (BgTaskStatus::Failed, st.code(), true),
            CommandOutcome::Exited(Err(_)) => (BgTaskStatus::Failed, None, true),
        };
        Self {
            status,
            exit_code,
            persist,
            wake: notify_on_finish && status != BgTaskStatus::Stopped,
        }
    }

    pub(super) fn from_timer(outcome: TimerOutcome) -> Self {
        let (status, persist, wake) = match outcome {
            TimerOutcome::Fired => (BgTaskStatus::Completed, true, true),
            TimerOutcome::Cancelled => (BgTaskStatus::Stopped, true, false),
            // 停机仅停止内存协程，不覆盖落盘状态，重启后按原定时间恢复或补发一次逾期唤醒。
            TimerOutcome::Shutdown => (BgTaskStatus::Stopped, false, false),
        };
        Self {
            status,
            exit_code: None,
            persist,
            wake,
        }
    }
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

/// 两条管道共享 500ms 宽限；超时后显式取消并等待，不让 JoinHandle 被丢弃后继续运行。
pub(super) async fn drain_log_pumps(mut pumps: [Option<JoinHandle<()>>; 2]) -> bool {
    let drained = tokio::time::timeout(Duration::from_millis(500), async {
        for slot in &mut pumps {
            if let Some(handle) = slot.as_mut() {
                let _ = handle.await;
                *slot = None;
            }
        }
    })
    .await
    .is_ok();
    for handle in pumps.into_iter().flatten() {
        handle.abort();
        let _ = handle.await;
    }
    drained
}

/// 采样同进程组内除组长外的存活后代 `(pid, started)` 身份（必须在 `child.wait()` 回收组长之前调用）。
#[cfg(unix)]
async fn sample_group_descendants(leader_pid: u32) -> Vec<(u32, String)> {
    mesh_execution::snapshot_processes()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row.pgid == leader_pid && row.pid != leader_pid)
        .map(|row| (row.pid, row.started))
        .collect()
}

/// 在 `child.try_wait()` 回收组长之前采样同组存活后代，彻底避免 `wait()` 之后 PID/PGID 复用裸调 `killpg`。
pub(super) async fn wait_child_with_pre_reap_group(
    child: &mut tokio::process::Child,
    leader_pid: Option<u32>,
    cancel_rx: &mut watch::Receiver<bool>,
    stopping: &mut watch::Receiver<bool>,
) -> (CommandOutcome, Vec<(u32, String)>) {
    #[cfg(unix)]
    if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child()) {
        loop {
            let sampled = match leader_pid {
                Some(pid) => sample_group_descendants(pid).await,
                None => Vec::new(),
            };
            match child.try_wait() {
                Ok(Some(status)) => return (CommandOutcome::Exited(Ok(status)), sampled),
                Err(err) => return (CommandOutcome::Exited(Err(err)), sampled),
                Ok(None) => {}
            }
            tokio::select! {
                biased;
                _ = wait_cancelled(cancel_rx) => {
                    mesh_execution::terminate(child).await;
                    return (CommandOutcome::Cancelled, Vec::new());
                }
                _ = wait_cancelled(stopping) => {
                    mesh_execution::terminate(child).await;
                    return (CommandOutcome::Shutdown, Vec::new());
                }
                _ = sig.recv() => {}
            }
        }
    }
    #[cfg(not(unix))]
    let _ = leader_pid;
    let outcome = tokio::select! {
        biased;
        _ = wait_cancelled(cancel_rx) => {
            mesh_execution::terminate(child).await;
            CommandOutcome::Cancelled
        }
        _ = wait_cancelled(stopping) => {
            mesh_execution::terminate(child).await;
            CommandOutcome::Shutdown
        }
        res = child.wait() => CommandOutcome::Exited(res),
    };
    (outcome, Vec::new())
}

/// 仅对回收组长前采样到的存活后代逐个复核 `(pgid, started)` 身份后终止，绝不按已回收 PGID 盲杀。
pub(super) async fn reap_verified_descendants(
    leader_pid: Option<u32>,
    descendants: &[(u32, String)],
) {
    #[cfg(unix)]
    if let Some(pgid) = leader_pid {
        for (pid, expected_start) in descendants {
            if let Some((cur_pgid, cur_started)) = mesh_execution::process_identity(*pid).await
                && cur_pgid == pgid
                && cur_started == *expected_start
            {
                let _ = mesh_execution::kill_pid(*pid, mesh_execution::ProcessSignal::Kill);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (leader_pid, descendants);
}
