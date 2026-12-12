//! Hub 托管后台命令与定时唤醒引擎（零跨层依赖：完成后经回调通知上层唤醒对应会话）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use chrono::Utc;
use mesh_protocol::{BgTaskInfo, BgTaskKind, BgTaskStatus, Event, EventEnvelope};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{Mutex, Notify, broadcast, watch};
use tokio::task::JoinHandle;

use crate::workspace::bg_util::{
    LogBuf, build_shell_command, clean_name, format_elapsed, short_task_id,
};
use crate::workspace::traits::WorkspaceError;

const MAX_RUNNING_PER_SESSION: usize = 16;
const MAX_FINISHED_PER_SESSION: usize = 20;
const WAKE_TAIL_CHARS: usize = 3_000;

/// 后台任务完成或定时器触发后发往会话层的唤醒负载。
#[derive(Debug, Clone)]
pub struct BgWakeNotice {
    pub session_id: String,
    pub message: String,
}

/// 唤醒回调（由 `lib.rs` 注入，调用 `sessions.send_system_message`，严禁 `workspace` 反向依赖 `sessions`）。
pub type BgWakeCallback = Arc<dyn Fn(BgWakeNotice) + Send + Sync>;

struct TaskState {
    status: BgTaskStatus,
    pid: Option<u32>,
    exit_code: Option<i32>,
    finished_at: Option<i64>,
    log: LogBuf,
}

struct ManagedTask {
    id: String,
    name: String,
    kind: BgTaskKind,
    command: String,
    started_at: i64,
    fire_at: Option<i64>,
    state: StdMutex<TaskState>,
    stopped: AtomicBool,
    cancel: watch::Sender<bool>,
}

impl ManagedTask {
    fn snapshot(&self) -> BgTaskInfo {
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

/// Hub 托管后台命令与定时唤醒管理器。
pub struct BackgroundTaskManager {
    data_dir: PathBuf,
    tasks: Arc<Mutex<HashMap<String, Vec<Arc<ManagedTask>>>>>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
    on_wake: Arc<StdMutex<Option<BgWakeCallback>>>,
    shutdown: Arc<Notify>,
}

impl BackgroundTaskManager {
    pub fn new(ephemeral_tx: broadcast::Sender<EventEnvelope>, data_dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            data_dir,
            tasks: Arc::new(Mutex::new(HashMap::new())),
            ephemeral_tx,
            on_wake: Arc::new(StdMutex::new(None)),
            shutdown: Arc::new(Notify::new()),
        })
    }

    /// 注入任务完工唤醒回调（由 `lib.rs` 装配到 `SessionManager::send_system_message`）。
    pub fn set_wake_callback(&self, cb: BgWakeCallback) {
        let mut guard = self.on_wake.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(cb);
    }

    pub fn shutdown_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.shutdown)
    }

    /// 在指定目录以后台托管方式启动一条 Shell 命令，退出后自动按需唤醒所属会话。
    pub async fn spawn_command(
        self: &Arc<Self>,
        session_id: &str,
        cwd: PathBuf,
        name: Option<String>,
        command: String,
        notify_on_finish: bool,
    ) -> Result<BgTaskInfo, WorkspaceError> {
        let cmd_text = command.trim().to_owned();
        if cmd_text.is_empty() {
            return Err(WorkspaceError::InvalidPath("后台命令不能为空".into()));
        }
        if !tokio::fs::metadata(&cwd).await.is_ok_and(|m| m.is_dir()) {
            return Err(WorkspaceError::NotFound(format!(
                "工作目录不存在: {}",
                cwd.display()
            )));
        }
        self.ensure_capacity(session_id).await?;

        let scope = mesh_execution::SessionScope::new(&self.data_dir, session_id)
            .map_err(|e| WorkspaceError::InvalidPath(e.to_string()))?;
        let mut proc_cmd = build_shell_command(&scope, &cmd_text, &cwd)
            .map_err(|e| WorkspaceError::Io(format!("建立后台任务隔离失败: {e}")))?;
        proc_cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = proc_cmd
            .spawn()
            .map_err(|err| WorkspaceError::Io(format!("启动后台命令失败: {err}")))?;
        let pid = child.id();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let id = short_task_id("bg");
        let display_name = clean_name(name, &cmd_text);
        let started_at = Utc::now().timestamp_millis();
        let task = Arc::new(ManagedTask {
            id,
            name: display_name,
            kind: BgTaskKind::Command,
            command: cmd_text,
            started_at,
            fire_at: None,
            state: StdMutex::new(TaskState {
                status: BgTaskStatus::Running,
                pid,
                exit_code: None,
                finished_at: None,
                log: LogBuf::default(),
            }),
            stopped: AtomicBool::new(false),
            cancel: watch::channel(false).0,
        });

        self.insert_task(session_id, Arc::clone(&task)).await;
        let info = task.snapshot();
        self.emit_changed(session_id);

        let out_pump = stdout.map(|out| spawn_log_pump(out, Arc::clone(&task)));
        let err_pump = stderr.map(|err| spawn_log_pump(err, Arc::clone(&task)));

        let mgr = Arc::clone(self);
        let sid = session_id.to_owned();
        let task_run = Arc::clone(&task);
        let mut cancel_rx = task.cancel.subscribe();
        let shutdown = Arc::clone(&self.shutdown);
        tokio::spawn(async move {
            let status_res = tokio::select! {
                res = child.wait() => Some(res),
                _ = wait_cancelled(&mut cancel_rx) => {
                    mesh_execution::terminate(&mut child).await;
                    None
                }
                _ = shutdown.notified() => {
                    task_run.stopped.store(true, Ordering::SeqCst);
                    mesh_execution::terminate(&mut child).await;
                    None
                }
            };
            // 等待日志泵自然读到 EOF（带 500ms 有界护栏，避免固定 sleep 截断末尾报错输出）。
            let _ = tokio::time::timeout(Duration::from_millis(500), async {
                if let Some(h) = out_pump {
                    let _ = h.await;
                }
                if let Some(h) = err_pump {
                    let _ = h.await;
                }
            })
            .await;

            let finished_at = Utc::now().timestamp_millis();
            let manually_stopped = task_run.stopped.load(Ordering::SeqCst);
            let (final_status, exit_code) = if manually_stopped {
                (BgTaskStatus::Stopped, None)
            } else {
                match status_res {
                    Some(Ok(st)) => {
                        let code = st.code();
                        if st.success() {
                            (BgTaskStatus::Completed, code)
                        } else {
                            (BgTaskStatus::Failed, code)
                        }
                    }
                    _ => (BgTaskStatus::Failed, None),
                }
            };
            let tail_log = {
                let mut guard = task_run.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.status = final_status;
                guard.exit_code = exit_code;
                guard.finished_at = Some(finished_at);
                guard.log.text_and_truncated(WAKE_TAIL_CHARS).0
            };
            mgr.prune_finished(&sid).await;
            mgr.emit_changed(&sid);

            if notify_on_finish && !manually_stopped {
                let dur = format_elapsed(finished_at.saturating_sub(task_run.started_at));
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
                    task_run.name, task_run.id, state_text, code_text, dur
                );
                let trimmed_tail = tail_log.trim();
                if !trimmed_tail.is_empty() {
                    msg.push_str("\n最近输出：\n```\n");
                    msg.push_str(trimmed_tail);
                    msg.push_str("\n```");
                }
                mgr.fire_wake(&sid, msg);
            }
        });

        Ok(info)
    }

    /// 创建一次性定时唤醒任务（1 秒 ~ 24 小时），到点自动把 `prompt` 注入所属会话。
    pub async fn schedule_timer(
        self: &Arc<Self>,
        session_id: &str,
        name: Option<String>,
        delay_secs: u64,
        prompt: String,
    ) -> Result<BgTaskInfo, WorkspaceError> {
        let secs = delay_secs.clamp(1, 86_400);
        self.schedule_timer_duration(session_id, name, Duration::from_secs(secs), prompt)
            .await
    }

    pub(crate) async fn schedule_timer_duration(
        self: &Arc<Self>,
        session_id: &str,
        name: Option<String>,
        delay: Duration,
        prompt: String,
    ) -> Result<BgTaskInfo, WorkspaceError> {
        let text = prompt.trim().to_owned();
        if text.is_empty() {
            return Err(WorkspaceError::InvalidPath("定时唤醒内容不能为空".into()));
        }
        self.ensure_capacity(session_id).await?;

        let id = short_task_id("tmr");
        let display_name = clean_name(name, &text);
        let started_at = Utc::now().timestamp_millis();
        let fire_at = started_at.saturating_add(delay.as_millis() as i64);
        let task = Arc::new(ManagedTask {
            id,
            name: display_name,
            kind: BgTaskKind::Timer,
            command: text.clone(),
            started_at,
            fire_at: Some(fire_at),
            state: StdMutex::new(TaskState {
                status: BgTaskStatus::Running,
                pid: None,
                exit_code: None,
                finished_at: None,
                log: LogBuf::default(),
            }),
            stopped: AtomicBool::new(false),
            cancel: watch::channel(false).0,
        });

        self.insert_task(session_id, Arc::clone(&task)).await;
        let info = task.snapshot();
        self.emit_changed(session_id);

        let mgr = Arc::clone(self);
        let sid = session_id.to_owned();
        let task_run = Arc::clone(&task);
        let mut cancel_rx = task.cancel.subscribe();
        let shutdown = Arc::clone(&self.shutdown);
        tokio::spawn(async move {
            let fired = tokio::select! {
                _ = tokio::time::sleep(delay) => true,
                _ = wait_cancelled(&mut cancel_rx) => false,
                _ = shutdown.notified() => {
                    task_run.stopped.store(true, Ordering::SeqCst);
                    false
                }
            };
            let finished_at = Utc::now().timestamp_millis();
            let manually_stopped = !fired || task_run.stopped.load(Ordering::SeqCst);
            {
                let mut guard = task_run.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.status = if manually_stopped {
                    BgTaskStatus::Stopped
                } else {
                    BgTaskStatus::Completed
                };
                guard.finished_at = Some(finished_at);
            }
            mgr.prune_finished(&sid).await;
            mgr.emit_changed(&sid);

            if !manually_stopped {
                let msg = format!(
                    "[定时唤醒] 「{}」（task_id: {}）已到点：\n{}",
                    task_run.name, task_run.id, text
                );
                mgr.fire_wake(&sid, msg);
            }
        });

        Ok(info)
    }

    pub async fn list(&self, session_id: &str) -> Vec<BgTaskInfo> {
        let guard = self.tasks.lock().await;
        let Some(items) = guard.get(session_id) else {
            return Vec::new();
        };
        let mut out: Vec<BgTaskInfo> = items.iter().map(|t| t.snapshot()).collect();
        out.sort_by(|a, b| {
            let a_run = a.status == BgTaskStatus::Running;
            let b_run = b.status == BgTaskStatus::Running;
            b_run
                .cmp(&a_run)
                .then_with(|| b.started_at.cmp(&a.started_at))
        });
        out
    }

    pub async fn read_log(
        &self,
        session_id: &str,
        task_id: &str,
        max_chars: usize,
    ) -> Result<(String, bool), WorkspaceError> {
        let task = self.find_task(session_id, task_id).await?;
        let guard = task.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard.log.text_and_truncated(max_chars.clamp(256, 65_536)))
    }

    pub async fn stop(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Result<BgTaskInfo, WorkspaceError> {
        let task = self.find_task(session_id, task_id).await?;
        task.stopped.store(true, Ordering::SeqCst);
        {
            let mut guard = task.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.status == BgTaskStatus::Running {
                guard.status = BgTaskStatus::Stopped;
                guard.finished_at = Some(Utc::now().timestamp_millis());
            }
        }
        let _ = task.cancel.send(true);
        self.emit_changed(session_id);
        Ok(task.snapshot())
    }

    /// 停止并取消指定会话下的全部活跃后台任务与定时器，并回收任务表释放日志内存。
    pub async fn stop_for_session(&self, session_id: &str) {
        let running: Vec<Arc<ManagedTask>> = {
            let mut guard = self.tasks.lock().await;
            guard.remove(session_id).unwrap_or_default()
        };
        for task in running {
            task.stopped.store(true, Ordering::SeqCst);
            let _ = task.cancel.send(true);
        }
        self.emit_changed(session_id);
    }

    async fn ensure_capacity(&self, session_id: &str) -> Result<(), WorkspaceError> {
        let guard = self.tasks.lock().await;
        let running = guard
            .get(session_id)
            .map(|items| {
                items
                    .iter()
                    .filter(|t| t.snapshot().status == BgTaskStatus::Running)
                    .count()
            })
            .unwrap_or(0);
        if running >= MAX_RUNNING_PER_SESSION {
            return Err(WorkspaceError::InvalidPath(format!(
                "单会话最多同时运行 {MAX_RUNNING_PER_SESSION} 个后台任务"
            )));
        }
        Ok(())
    }

    async fn insert_task(&self, session_id: &str, task: Arc<ManagedTask>) {
        let mut guard = self.tasks.lock().await;
        guard.entry(session_id.to_owned()).or_default().push(task);
    }

    async fn find_task(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Result<Arc<ManagedTask>, WorkspaceError> {
        let guard = self.tasks.lock().await;
        guard
            .get(session_id)
            .and_then(|items| items.iter().find(|t| t.id == task_id).cloned())
            .ok_or_else(|| WorkspaceError::NotFound(format!("未找到后台任务: {task_id}")))
    }

    async fn prune_finished(&self, session_id: &str) {
        let mut guard = self.tasks.lock().await;
        let Some(items) = guard.get_mut(session_id) else {
            return;
        };
        let mut finished_count = 0usize;
        let mut keep = Vec::with_capacity(items.len());
        for task in items.iter().rev() {
            let is_run = task.snapshot().status == BgTaskStatus::Running;
            if is_run || finished_count < MAX_FINISHED_PER_SESSION {
                if !is_run {
                    finished_count += 1;
                }
                keep.push(Arc::clone(task));
            }
        }
        keep.reverse();
        *items = keep;
    }

    fn emit_changed(&self, session_id: &str) {
        let _ = self.ephemeral_tx.send(EventEnvelope {
            seq: 0,
            ts: Utc::now().timestamp_millis(),
            session_id: Some(session_id.to_owned()),
            event: Event::BgTasksChanged,
        });
    }

    fn fire_wake(&self, session_id: &str, message: String) {
        let cb = self
            .on_wake
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb(BgWakeNotice {
                session_id: session_id.to_owned(),
                message,
            });
        }
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

fn spawn_log_pump<R: AsyncRead + Unpin + Send + 'static>(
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

#[cfg(test)]
#[path = "bg_tasks_tests.rs"]
mod tests;
