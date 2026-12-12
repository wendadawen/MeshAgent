//! 单个托管后台任务状态机与会话任务桶。

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use chrono::Utc;
use mesh_protocol::{BgTaskInfo, BgTaskKind, BgTaskStatus};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::workspace::bg_tasks::store::{MAX_PERSISTED_LOG_BYTES, PersistedTask};
use crate::workspace::bg_util::{LogBuf, clean_name, short_task_id};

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

    /// 原子地从运行态迁移到唯一终态；若已进入终态则保持原状并返回 false。
    pub(super) fn finish(
        &self,
        status: BgTaskStatus,
        exit_code: Option<i32>,
        finished_at: i64,
    ) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.status != BgTaskStatus::Running {
            return false;
        }
        guard.status = status;
        guard.exit_code = exit_code;
        guard.finished_at = Some(finished_at);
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
}

#[derive(Default)]
pub(super) struct SessionTasks {
    pub(super) items: Vec<Arc<ManagedTask>>,
    /// 按会话隔离的唤醒闸门：避免在全局任务表锁下执行外部回调，同时保证归档等待在途唤醒完成。
    pub(super) wake_gate: Arc<Mutex<()>>,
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
