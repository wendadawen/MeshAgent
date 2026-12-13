//! Hub 托管后台命令与定时唤醒引擎（零跨层依赖：完成后经回调通知上层唤醒对应会话）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use chrono::Utc;
use mesh_protocol::{BgTaskInfo, BgTaskKind, BgTaskStatus, Event, EventEnvelope};
use tokio::sync::{Mutex, Notify, broadcast, watch};

use crate::workspace::bg_util::build_shell_command;
use crate::workspace::traits::WorkspaceError;

mod recovery;
mod store;
mod task;

use self::recovery::format_timer_wake_message;
use self::store::{
    PersistedTask, SNAPSHOT_VERSION, SessionSnapshot, SnapshotStore, is_valid_session_id,
};
#[cfg(test)]
use self::task::MAX_FINISHED_PER_SESSION;
use self::task::{
    CommandOutcome, ManagedTask, SessionTasks, TimerOutcome, build_updated_snapshot,
    check_capacity_locked, prune_finished_locked, spawn_log_pump, wait_cancelled,
};

/// 后台任务完成或定时器触发后发往会话层的唤醒负载。
#[derive(Debug, Clone)]
pub struct BgWakeNotice {
    pub session_id: String,
    pub message: String,
}

/// 唤醒回调（由 `lib.rs` 注入，调用 `sessions.send_system_message`，严禁 `workspace` 反向依赖 `sessions`）。
pub type BgWakeCallback = Arc<dyn Fn(BgWakeNotice) + Send + Sync>;

/// Hub 托管后台命令与定时唤醒管理器。
pub struct BackgroundTaskManager {
    data_dir: PathBuf,
    store: SnapshotStore,
    tasks: Arc<Mutex<HashMap<String, SessionTasks>>>,
    /// 按会话隔离的快照落盘锁（弱引用自动回收，严格位于 `wake_gate` 之后、`tasks` 之前）。
    io_locks: StdMutex<HashMap<String, Weak<Mutex<()>>>>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
    on_wake: Arc<StdMutex<Option<BgWakeCallback>>>,
    shutdown: Arc<Notify>,
}

impl BackgroundTaskManager {
    pub fn new(ephemeral_tx: broadcast::Sender<EventEnvelope>, data_dir: PathBuf) -> Arc<Self> {
        let store = SnapshotStore::new(&data_dir);
        Arc::new(Self {
            data_dir,
            store,
            tasks: Arc::new(Mutex::new(HashMap::new())),
            io_locks: StdMutex::new(HashMap::new()),
            ephemeral_tx,
            on_wake: Arc::new(StdMutex::new(None)),
            shutdown: Arc::new(Notify::new()),
        })
    }

    /// 启动恢复：仅恢复有效未归档会话的持久化命令与定时器，并清理失效快照。
    pub async fn restore(self: &Arc<Self>, active_session_ids: &[String]) {
        recovery::restore_all(self, active_session_ids).await;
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

        let (info, wake_gate) = match self
            .persist_and_insert(session_id, Arc::clone(&task), true)
            .await
        {
            Ok(inserted) => inserted,
            Err(err) => {
                mesh_execution::terminate(&mut child).await;
                return Err(err);
            }
        };
        self.emit_changed(session_id);

        let out_pump = stdout.map(|out| spawn_log_pump(out, Arc::clone(&task)));
        let err_pump = stderr.map(|err| spawn_log_pump(err, Arc::clone(&task)));

        let mgr = Arc::clone(self);
        let sid = session_id.to_owned();
        let task_run = Arc::clone(&task);
        tokio::spawn(async move {
            let outcome = tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel_rx) => {
                    mesh_execution::terminate(&mut child).await;
                    CommandOutcome::Cancelled
                }
                _ = &mut shutdown_fut => {
                    mesh_execution::terminate(&mut child).await;
                    CommandOutcome::Shutdown
                }
                res = child.wait() => CommandOutcome::Exited(res),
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

            // Hub 优雅停机时不覆盖落盘的 Running 状态，交由下次启动统一核实并标记重启中断。
            let (final_status, exit_code, should_persist) = match outcome {
                CommandOutcome::Cancelled => (BgTaskStatus::Stopped, None, true),
                CommandOutcome::Shutdown => (BgTaskStatus::Stopped, None, false),
                CommandOutcome::Exited(Ok(st)) => {
                    let code = st.code();
                    if st.success() {
                        (BgTaskStatus::Completed, code, true)
                    } else {
                        (BgTaskStatus::Failed, code, true)
                    }
                }
                CommandOutcome::Exited(Err(_)) => (BgTaskStatus::Failed, None, true),
            };
            let will_wake = notify_on_finish && final_status != BgTaskStatus::Stopped;
            mgr.finish_and_notify(
                &sid,
                &task_run,
                &wake_gate,
                final_status,
                exit_code,
                should_persist,
                will_wake.then_some(|finished_at: i64| {
                    task_run.format_command_wake(final_status, exit_code, finished_at)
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
        if !is_valid_session_id(session_id) {
            return Err(WorkspaceError::InvalidPath(format!(
                "非法会话编号: {session_id}"
            )));
        }

        let (task, cancel_rx) = ManagedTask::new(BgTaskKind::Timer, name, text, None, Some(delay));
        let (info, wake_gate) = self
            .persist_and_insert(session_id, Arc::clone(&task), true)
            .await?;
        self.emit_changed(session_id);
        self.spawn_timer_driver(session_id.to_owned(), task, wake_gate, cancel_rx, delay);
        Ok(info)
    }

    fn spawn_timer_driver(
        self: &Arc<Self>,
        sid: String,
        task_run: Arc<ManagedTask>,
        wake_gate: Arc<Mutex<()>>,
        mut cancel_rx: watch::Receiver<bool>,
        delay: Duration,
    ) {
        let sleep = tokio::time::sleep(delay);
        let mut shutdown_fut = Box::pin(Arc::clone(&self.shutdown).notified_owned());
        shutdown_fut.as_mut().enable();

        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            let outcome = tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel_rx) => TimerOutcome::Cancelled,
                _ = &mut shutdown_fut => TimerOutcome::Shutdown,
                _ = sleep => TimerOutcome::Fired,
            };
            // 停机仅停止当前内存协程，不覆盖落盘状态，确保重启后按原定时间恢复或补发一次逾期唤醒。
            let (target_status, should_persist, fired) = match outcome {
                TimerOutcome::Fired => (BgTaskStatus::Completed, true, true),
                TimerOutcome::Cancelled => (BgTaskStatus::Stopped, true, false),
                TimerOutcome::Shutdown => (BgTaskStatus::Stopped, false, false),
            };
            mgr.finish_and_notify(
                &sid,
                &task_run,
                &wake_gate,
                target_status,
                None,
                should_persist,
                fired.then_some(|_: i64| {
                    format_timer_wake_message(&task_run.name, &task_run.id, &task_run.command)
                }),
            )
            .await;
        });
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
        let io_lock = self.session_io_lock(session_id);
        let _io_guard = io_lock.lock().await;

        let (task, finished_at, prospective) = {
            let guard = self.tasks.lock().await;
            let bucket = guard
                .get(session_id)
                .ok_or_else(|| WorkspaceError::NotFound(format!("未找到后台任务: {task_id}")))?;
            let task = bucket
                .items
                .iter()
                .find(|t| t.id == task_id)
                .cloned()
                .ok_or_else(|| WorkspaceError::NotFound(format!("未找到后台任务: {task_id}")))?;
            if !task.is_running() {
                return Ok(task.snapshot());
            }
            let now = Utc::now().timestamp_millis().max(task.started_at);
            let snap =
                build_updated_snapshot(session_id, bucket, &task, BgTaskStatus::Stopped, None, now);
            (task, now, snap)
        };

        // 取消必须先成功落盘，否则返回错误且不篡改内存状态，避免重启后复活。
        self.store
            .write_or_remove(session_id.to_owned(), Some(prospective))
            .await
            .map_err(|err| WorkspaceError::Io(format!("持久化取消状态失败: {err}")))?;

        let (info, transitioned) = {
            let mut guard = self.tasks.lock().await;
            let still_present = guard
                .get(session_id)
                .is_some_and(|bucket| bucket.items.iter().any(|t| Arc::ptr_eq(t, &task)));
            let transitioned = if still_present {
                let ok = task.cancel_running(finished_at);
                if ok {
                    prune_finished_locked(&mut guard, session_id, Some(&task));
                }
                ok
            } else {
                false
            };
            (task.snapshot(), transitioned)
        };
        drop(_io_guard);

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
        // 在唤醒闸门之外清理持久化快照（严格遵守 wake_gate -> io_lock -> tasks 锁序）。
        let io_lock = self.session_io_lock(session_id);
        let _io_guard = io_lock.lock().await;
        let current = {
            let guard = self.tasks.lock().await;
            guard.get(session_id).map(|b| SessionSnapshot {
                version: SNAPSHOT_VERSION,
                session_id: session_id.to_owned(),
                tasks: b.items.iter().map(|t| t.to_persisted()).collect(),
            })
        };
        if let Err(err) = self
            .store
            .write_or_remove(session_id.to_owned(), current)
            .await
        {
            tracing::warn!(session_id, error = %err, "归档清理后台任务快照失败");
        }
        drop(_io_guard);
        self.emit_changed(session_id);
    }

    /// 在会话级唤醒闸门内完成持久化与唯一终态提交，释放全局任务表锁后再投递事件与唤醒回调。
    #[allow(clippy::too_many_arguments)]
    async fn finish_and_notify<F>(
        &self,
        session_id: &str,
        task: &Arc<ManagedTask>,
        wake_gate: &Mutex<()>,
        status: BgTaskStatus,
        exit_code: Option<i32>,
        should_persist: bool,
        build_wake: Option<F>,
    ) where
        F: FnOnce(i64) -> String,
    {
        let _wake = if build_wake.is_some() {
            Some(wake_gate.lock().await)
        } else {
            None
        };
        let io_lock = should_persist.then(|| self.session_io_lock(session_id));
        let _io_guard = match io_lock.as_ref() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        let finished_at = Utc::now().timestamp_millis().max(task.started_at);

        let mut persist_failed = false;
        if should_persist {
            let prospective = {
                let guard = self.tasks.lock().await;
                let Some(bucket) = guard
                    .get(session_id)
                    .filter(|b| b.items.iter().any(|t| Arc::ptr_eq(t, task)))
                else {
                    task.finish(BgTaskStatus::Stopped, None, finished_at);
                    return;
                };
                if !task.is_running() {
                    return;
                }
                build_updated_snapshot(session_id, bucket, task, status, exit_code, finished_at)
            };
            // 终态落盘失败时必须释放运行槽位并标为失败未送达，但绝不触发唤醒回调。
            if let Err(err) = self
                .store
                .write_or_remove(session_id.to_owned(), Some(prospective))
                .await
            {
                tracing::warn!(
                    session_id,
                    task_id = %task.id,
                    error = %err,
                    "后台任务终态落盘失败，标记未送达并跳过唤醒"
                );
                persist_failed = true;
            }
        }

        let (commit_status, commit_note) = if persist_failed {
            (
                BgTaskStatus::Failed,
                Some("[状态落盘失败] 任务已结束，但结果未能持久化且未发送唤醒通知。"),
            )
        } else {
            (status, None)
        };
        let transitioned = {
            let mut guard = self.tasks.lock().await;
            let still_present = guard
                .get(session_id)
                .is_some_and(|bucket| bucket.items.iter().any(|t| Arc::ptr_eq(t, task)));
            if !still_present {
                task.finish(BgTaskStatus::Stopped, None, finished_at);
                false
            } else if task.finish_with_note(commit_status, exit_code, finished_at, commit_note) {
                prune_finished_locked(&mut guard, session_id, Some(task));
                true
            } else {
                false
            }
        };
        drop(_io_guard);
        if !transitioned {
            return;
        }
        self.emit_changed(session_id);
        if !persist_failed && let Some(build) = build_wake {
            self.fire_wake(session_id, build(finished_at));
        }
    }

    async fn persist_and_insert(
        &self,
        session_id: &str,
        task: Arc<ManagedTask>,
        check_capacity: bool,
    ) -> Result<(BgTaskInfo, Arc<Mutex<()>>), WorkspaceError> {
        let io_lock = self.session_io_lock(session_id);
        let _io_guard = io_lock.lock().await;

        let prospective = {
            let guard = self.tasks.lock().await;
            if check_capacity {
                check_capacity_locked(&guard, session_id)?;
            }
            let mut tasks: Vec<PersistedTask> = guard
                .get(session_id)
                .map(|b| b.items.iter().map(|t| t.to_persisted()).collect())
                .unwrap_or_default();
            tasks.push(task.to_persisted());
            SessionSnapshot {
                version: SNAPSHOT_VERSION,
                session_id: session_id.to_owned(),
                tasks,
            }
        };

        self.store
            .write_or_remove(session_id.to_owned(), Some(prospective))
            .await
            .map_err(|err| WorkspaceError::Io(format!("持久化后台任务失败: {err}")))?;

        let mut guard = self.tasks.lock().await;
        if check_capacity {
            check_capacity_locked(&guard, session_id)?;
        }
        let info = task.snapshot();
        let bucket = guard.entry(session_id.to_owned()).or_default();
        bucket.items.push(task);
        Ok((info, Arc::clone(&bucket.wake_gate)))
    }

    fn session_io_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.io_locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = locks.get(session_id).and_then(Weak::upgrade) {
            return existing;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(session_id.to_owned(), Arc::downgrade(&lock));
        lock
    }

    async fn ensure_capacity(&self, session_id: &str) -> Result<(), WorkspaceError> {
        let guard = self.tasks.lock().await;
        check_capacity_locked(&guard, session_id)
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

#[cfg(test)]
#[path = "bg_tasks_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "bg_tasks/recovery_tests.rs"]
mod recovery_tests;

#[cfg(test)]
#[path = "bg_tasks/retention_tests.rs"]
mod retention_tests;
