//! Hub 托管后台命令与定时唤醒引擎（零跨层依赖：完成后经回调通知上层唤醒对应会话）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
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
    cancel: watch::Sender<bool>,
}

impl ManagedTask {
    fn new(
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

    fn is_running(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.status == BgTaskStatus::Running
    }

    /// 原子地从运行态迁移到唯一终态；若已进入终态则保持原状并返回 false。
    fn finish(&self, status: BgTaskStatus, exit_code: Option<i32>, finished_at: i64) -> bool {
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
    fn cancel_running(&self, finished_at: i64) -> bool {
        let transitioned = self.finish(BgTaskStatus::Stopped, None, finished_at);
        if transitioned {
            self.cancel.send_replace(true);
        }
        transitioned
    }

    fn tail_log(&self, max_chars: usize) -> String {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.log.text_and_truncated(max_chars).0
    }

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

#[derive(Default)]
struct SessionTasks {
    items: Vec<Arc<ManagedTask>>,
    /// 按会话隔离的唤醒闸门：避免在全局任务表锁下执行外部回调，同时保证归档等待在途唤醒完成。
    wake_gate: Arc<Mutex<()>>,
}

/// Hub 托管后台命令与定时唤醒管理器。
pub struct BackgroundTaskManager {
    data_dir: PathBuf,
    tasks: Arc<Mutex<HashMap<String, SessionTasks>>>,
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

        let (task, mut cancel_rx) =
            ManagedTask::new(BgTaskKind::Command, name, cmd_text, pid, None);
        let mut shutdown_fut = Box::pin(Arc::clone(&self.shutdown).notified_owned());
        shutdown_fut.as_mut().enable();

        let (info, wake_gate) = self
            .insert_task(session_id, Arc::clone(&task), false)
            .await?;
        self.emit_changed(session_id);

        let out_pump = stdout.map(|out| spawn_log_pump(out, Arc::clone(&task)));
        let err_pump = stderr.map(|err| spawn_log_pump(err, Arc::clone(&task)));

        let mgr = Arc::clone(self);
        let sid = session_id.to_owned();
        let task_run = Arc::clone(&task);
        tokio::spawn(async move {
            let status_res = tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel_rx) => {
                    mesh_execution::terminate(&mut child).await;
                    None
                }
                _ = &mut shutdown_fut => {
                    mesh_execution::terminate(&mut child).await;
                    None
                }
                res = child.wait() => Some(res),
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

            let (final_status, exit_code) = match status_res {
                None => (BgTaskStatus::Stopped, None),
                Some(Ok(st)) => {
                    let code = st.code();
                    if st.success() {
                        (BgTaskStatus::Completed, code)
                    } else {
                        (BgTaskStatus::Failed, code)
                    }
                }
                Some(Err(_)) => (BgTaskStatus::Failed, None),
            };
            let will_wake = notify_on_finish && final_status != BgTaskStatus::Stopped;
            mgr.finish_and_notify(
                &sid,
                &task_run,
                &wake_gate,
                final_status,
                exit_code,
                will_wake.then_some(|finished_at: i64| {
                    let tail_log = task_run.tail_log(WAKE_TAIL_CHARS);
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
                    msg
                }),
            )
            .await;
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

        let (task, mut cancel_rx) =
            ManagedTask::new(BgTaskKind::Timer, name, text.clone(), None, Some(delay));
        let sleep = tokio::time::sleep(delay);
        let mut shutdown_fut = Box::pin(Arc::clone(&self.shutdown).notified_owned());
        shutdown_fut.as_mut().enable();

        let (info, wake_gate) = self
            .insert_task(session_id, Arc::clone(&task), true)
            .await?;
        self.emit_changed(session_id);

        let mgr = Arc::clone(self);
        let sid = session_id.to_owned();
        let task_run = Arc::clone(&task);
        tokio::spawn(async move {
            let fired = tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel_rx) => false,
                _ = &mut shutdown_fut => false,
                _ = sleep => true,
            };
            let target_status = if fired {
                BgTaskStatus::Completed
            } else {
                BgTaskStatus::Stopped
            };
            mgr.finish_and_notify(
                &sid,
                &task_run,
                &wake_gate,
                target_status,
                None,
                fired.then_some(|_: i64| {
                    format!(
                        "[定时唤醒] 「{}」（task_id: {}）已到点：\n{}",
                        task_run.name, task_run.id, text
                    )
                }),
            )
            .await;
        });

        Ok(info)
    }

    pub async fn list(&self, session_id: &str) -> Vec<BgTaskInfo> {
        let guard = self.tasks.lock().await;
        let Some(bucket) = guard.get(session_id) else {
            return Vec::new();
        };
        let mut out: Vec<BgTaskInfo> = bucket.items.iter().map(|t| t.snapshot()).collect();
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
        let now = Utc::now().timestamp_millis();
        let (info, transitioned) = {
            let mut guard = self.tasks.lock().await;
            let task = guard
                .get(session_id)
                .and_then(|bucket| bucket.items.iter().find(|t| t.id == task_id))
                .cloned()
                .ok_or_else(|| WorkspaceError::NotFound(format!("未找到后台任务: {task_id}")))?;
            let transitioned = task.cancel_running(now);
            if transitioned {
                prune_finished_locked(&mut guard, session_id);
            }
            (task.snapshot(), transitioned)
        };
        if transitioned {
            self.emit_changed(session_id);
        }
        Ok(info)
    }

    /// 停止并取消指定会话下的全部活跃后台任务与定时器，并回收任务表释放日志内存。
    pub async fn stop_for_session(&self, session_id: &str) {
        let now = Utc::now().timestamp_millis();
        let wake_gate = {
            let mut guard = self.tasks.lock().await;
            guard.remove(session_id).map(|bucket| {
                for task in bucket.items {
                    task.cancel_running(now);
                }
                bucket.wake_gate
            })
        };
        // 等待本会话已提交终态的在途唤醒完成，确保返回后不再产生任何唤醒。
        if let Some(gate) = wake_gate {
            let _drain = gate.lock().await;
        }
        self.emit_changed(session_id);
    }

    /// 在会话级唤醒闸门内完成唯一终态提交，释放全局任务表锁后再投递事件与唤醒回调。
    async fn finish_and_notify<F>(
        &self,
        session_id: &str,
        task: &Arc<ManagedTask>,
        wake_gate: &Mutex<()>,
        status: BgTaskStatus,
        exit_code: Option<i32>,
        build_wake: Option<F>,
    ) where
        F: FnOnce(i64) -> String,
    {
        let finished_at = Utc::now().timestamp_millis();
        let _wake = if build_wake.is_some() {
            Some(wake_gate.lock().await)
        } else {
            None
        };
        let transitioned = {
            let mut guard = self.tasks.lock().await;
            let still_present = guard
                .get(session_id)
                .is_some_and(|bucket| bucket.items.iter().any(|t| Arc::ptr_eq(t, task)));
            if !still_present {
                task.finish(BgTaskStatus::Stopped, None, finished_at);
                false
            } else if task.finish(status, exit_code, finished_at) {
                prune_finished_locked(&mut guard, session_id);
                true
            } else {
                false
            }
        };
        if !transitioned {
            return;
        }
        self.emit_changed(session_id);
        if let Some(build) = build_wake {
            self.fire_wake(session_id, build(finished_at));
        }
    }

    async fn ensure_capacity(&self, session_id: &str) -> Result<(), WorkspaceError> {
        let guard = self.tasks.lock().await;
        check_capacity_locked(&guard, session_id)
    }

    async fn insert_task(
        &self,
        session_id: &str,
        task: Arc<ManagedTask>,
        check_capacity: bool,
    ) -> Result<(BgTaskInfo, Arc<Mutex<()>>), WorkspaceError> {
        let mut guard = self.tasks.lock().await;
        if check_capacity {
            check_capacity_locked(&guard, session_id)?;
        }
        let info = task.snapshot();
        let bucket = guard.entry(session_id.to_owned()).or_default();
        bucket.items.push(task);
        Ok((info, Arc::clone(&bucket.wake_gate)))
    }

    async fn find_task(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Result<Arc<ManagedTask>, WorkspaceError> {
        let guard = self.tasks.lock().await;
        guard
            .get(session_id)
            .and_then(|bucket| bucket.items.iter().find(|t| t.id == task_id).cloned())
            .ok_or_else(|| WorkspaceError::NotFound(format!("未找到后台任务: {task_id}")))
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
    let _ = rx.wait_for(|&cancelled| cancelled).await;
}

fn check_capacity_locked(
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

fn prune_finished_locked(tasks: &mut HashMap<String, SessionTasks>, session_id: &str) {
    let Some(bucket) = tasks.get_mut(session_id) else {
        return;
    };
    let mut finished_count = 0usize;
    let mut keep = Vec::with_capacity(bucket.items.len());
    for task in bucket.items.iter().rev() {
        let is_run = task.is_running();
        if is_run || finished_count < MAX_FINISHED_PER_SESSION {
            if !is_run {
                finished_count += 1;
            }
            keep.push(Arc::clone(task));
        }
    }
    keep.reverse();
    bucket.items = keep;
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
