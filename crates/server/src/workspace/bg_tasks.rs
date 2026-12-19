//! Hub 托管后台命令与定时唤醒引擎（零跨层依赖：完成后经回调通知上层唤醒对应会话）。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use chrono::Utc;
use mesh_protocol::{BgTaskInfo, BgTaskKind, BgTaskStatus, Event, EventEnvelope};
use tokio::sync::{Mutex, broadcast, watch};

use crate::workspace::bg_util::build_shell_command;
use crate::workspace::traits::WorkspaceError;

mod clock;
mod delivery;
pub mod guard;
mod recovery;
mod retention;
mod store;
mod task;

use self::clock::now_ms;
use self::delivery::TaskCtx;
use self::store::{
    PersistedTask, SNAPSHOT_VERSION, SessionSnapshot, SnapshotStore, is_valid_session_id,
};
#[cfg(test)]
use self::task::MAX_FINISHED_PER_SESSION;
use self::task::{
    CommandOutcome, ManagedTask, SessionLockMap, SessionTasks, TaskEnd, TimerOutcome,
    build_updated_snapshot, check_capacity_locked, prune_finished_locked, spawn_log_pump,
    take_and_cancel_session, wait_cancelled,
};

/// 驱动退出时释放取消订阅；只在释放会话锁后等待，整批共享同一个时限。
async fn wait_commands(tasks: &[Arc<ManagedTask>]) {
    let wait = async {
        for task in tasks {
            if task.kind == BgTaskKind::Command
                && task
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pid
                    .is_some()
            {
                task.cancel.closed().await;
            }
        }
    };
    if tokio::time::timeout(Duration::from_secs(3), wait)
        .await
        .is_err()
    {
        tracing::warn!("等待后台命令退出超时，驱动将继续回收");
    }
}

/// 单条命令/定时唤醒 JSON 转义后的字节上限（64 KiB 正文 + 2 字节引号），确保单会话满配额元数据恒低于 4 MiB。
const MAX_TASK_TEXT_JSON_BYTES: usize = 64 * 1024 + 2;

fn check_text_limit(text: &str) -> Result<(), WorkspaceError> {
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

/// 后台任务完成或定时器触发后发往会话层的唤醒负载。
#[derive(Debug, Clone)]
pub struct BgWakeNotice {
    pub session_id: String,
    pub message: String,
}

/// 唤醒回调（由 `lib.rs` 注入，调用 `sessions.send_system_message`，严禁 `workspace` 反向依赖 `sessions`）。
pub type BgWakeCallback = Arc<
    dyn Fn(BgWakeNotice) -> futures_util::future::BoxFuture<'static, Result<(), String>>
        + Send
        + Sync,
>;

/// Hub 托管后台命令与定时唤醒管理器。
pub struct BackgroundTaskManager {
    store: SnapshotStore,
    tasks: Arc<Mutex<HashMap<String, SessionTasks>>>,
    /// 已归档/关闭会话封禁集（在 `io_lock` 内置位与校验，阻止晚到 `spawn_command`/`bg_mcp` 重新落盘）。
    closed_sessions: Arc<StdMutex<HashSet<String>>>,
    /// 按会话隔离的唤醒闸门（弱引用自动回收，严格位于 `io_lock` 与 `tasks` 之前）。
    wake_gates: SessionLockMap,
    /// 按会话隔离的快照落盘锁（弱引用自动回收，严格位于 `wake_gate` 之后、`tasks` 之前）。
    io_locks: SessionLockMap,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
    on_wake: Arc<StdMutex<Option<BgWakeCallback>>>,
    // 每个驱动与重试协程持有订阅直到收尾结束，保证停机能等待所有在途提交。
    stopping: watch::Sender<bool>,
}

impl BackgroundTaskManager {
    pub fn new(ephemeral_tx: broadcast::Sender<EventEnvelope>, data_dir: PathBuf) -> Arc<Self> {
        let store = SnapshotStore::new(&data_dir);
        Arc::new(Self {
            store,
            tasks: Arc::new(Mutex::new(HashMap::new())),
            closed_sessions: Arc::new(StdMutex::new(HashSet::new())),
            wake_gates: SessionLockMap::default(),
            io_locks: SessionLockMap::default(),
            ephemeral_tx,
            on_wake: Arc::new(StdMutex::new(None)),
            stopping: watch::channel(false).0,
        })
    }

    /// 取消归档会话时解除后台任务封禁。
    pub fn reopen_session(&self, session_id: &str) {
        self.closed_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    pub(crate) fn is_session_closed(&self, session_id: &str) -> bool {
        self.closed_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(session_id)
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

    pub(super) fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.stopping.subscribe()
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
        check_text_limit(&command)?;
        let cmd_text = command.trim().to_owned();
        if cmd_text.is_empty() {
            return Err(WorkspaceError::InvalidPath("后台命令不能为空".into()));
        }
        if self.is_session_closed(session_id) {
            return Err(WorkspaceError::Io("会话已归档，无法启动后台任务".into()));
        }
        if !tokio::fs::metadata(&cwd).await.is_ok_and(|m| m.is_dir()) {
            return Err(WorkspaceError::NotFound(format!(
                "工作目录不存在: {}",
                cwd.display()
            )));
        }
        self.ensure_capacity(session_id).await?;

        if !is_valid_session_id(session_id) {
            return Err(WorkspaceError::InvalidPath(format!(
                "非法会话编号: {session_id}"
            )));
        }
        // 在启动系统进程前登记订阅，让停机也能等待尚在查询进程身份的任务。
        let mut stopping = self.stopping.subscribe();
        if *stopping.borrow() {
            return Err(WorkspaceError::Io("Hub 正在停机，无法启动后台任务".into()));
        }
        let mut proc_cmd = build_shell_command(&cmd_text, &cwd);
        proc_cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = proc_cmd
            .spawn()
            .map_err(|err| WorkspaceError::Io(format!("启动后台命令失败: {err}")))?;
        let pid = child.id();
        let pid_start = match pid {
            Some(id) => mesh_execution::start_identity(id).await,
            None => None,
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let (task, mut cancel_rx) =
            ManagedTask::new(BgTaskKind::Command, name, cmd_text, pid, pid_start, None);
        let (info, wake_gate) = match self.persist_and_insert(session_id, Arc::clone(&task)).await {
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
            let (outcome, descendants) = task::wait_child_with_pre_reap_group(
                &mut child,
                pid,
                &mut cancel_rx,
                &mut stopping,
            )
            .await;
            if !task::drain_log_pumps([out_pump, err_pump]).await
                && matches!(outcome, CommandOutcome::Exited(_))
            {
                task::reap_verified_descendants(pid, &descendants).await;
            }
            let ctx = TaskCtx {
                session_id: &sid,
                task: &task_run,
                wake_gate: &wake_gate,
            };
            mgr.finish_and_notify(ctx, TaskEnd::from_command(outcome, notify_on_finish))
                .await;
            // 确保唤醒闸门先于 cancel_rx 释放，使 `cancel.closed()` 成为强引用完全回收的可靠同步点。
            drop(wake_gate);
            drop(cancel_rx);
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
        if secs != delay_secs {
            tracing::warn!(
                session_id,
                delay_secs,
                secs,
                "定时唤醒延迟超出 1 秒 ~ 24 小时范围，已自动校正"
            );
        }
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
        check_text_limit(&prompt)?;
        let text = prompt.trim().to_owned();
        if text.is_empty() {
            return Err(WorkspaceError::InvalidPath("定时唤醒内容不能为空".into()));
        }
        if !is_valid_session_id(session_id) {
            return Err(WorkspaceError::InvalidPath(format!(
                "非法会话编号: {session_id}"
            )));
        }

        let stopping = self.stopping.subscribe();
        let (task, cancel_rx) =
            ManagedTask::new(BgTaskKind::Timer, name, text, None, None, Some(delay));
        let (info, wake_gate) = self
            .persist_and_insert(session_id, Arc::clone(&task))
            .await?;
        self.emit_changed(session_id);
        self.spawn_timer_driver(session_id.to_owned(), task, wake_gate, cancel_rx, stopping);
        Ok(info)
    }

    /// 按墙钟 `fire_at` 分段等待的定时器驱动；正常创建与重启恢复共用，到点、取消、停机三者互斥收尾。
    fn spawn_timer_driver(
        self: &Arc<Self>,
        sid: String,
        task_run: Arc<ManagedTask>,
        wake_gate: Arc<Mutex<()>>,
        mut cancel_rx: watch::Receiver<bool>,
        mut stopping: watch::Receiver<bool>,
    ) {
        // 定时器必有 fire_at；缺失（畸形快照）按已到点处理。
        let fire_at = task_run.fire_at.unwrap_or(i64::MIN);

        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            let outcome = tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel_rx) => TimerOutcome::Cancelled,
                _ = wait_cancelled(&mut stopping) => TimerOutcome::Shutdown,
                _ = clock::wait_until(fire_at) => TimerOutcome::Fired,
            };
            let ctx = TaskCtx {
                session_id: &sid,
                task: &task_run,
                wake_gate: &wake_gate,
            };
            mgr.finish_and_notify(ctx, TaskEnd::from_timer(outcome))
                .await;
            // 确保唤醒闸门先于 cancel_rx 释放，使 `cancel.closed()` 成为强引用完全回收的可靠同步点。
            drop(wake_gate);
            drop(cancel_rx);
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

    #[cfg(test)]
    pub(super) async fn append_log_for_test(
        &self,
        session_id: &str,
        task_id: &str,
        line: &str,
    ) -> Result<(), String> {
        let task = self
            .find_task(session_id, task_id)
            .await
            .map_err(|e| e.to_string())?;
        task.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .log
            .append_line(line);
        Ok(())
    }

    pub async fn stop(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Result<BgTaskInfo, WorkspaceError> {
        let io_lock = self.io_locks.get_or_create(session_id);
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
                let info = task.snapshot();
                drop(guard);
                drop(_io_guard);
                if info.status == BgTaskStatus::Stopped {
                    wait_commands(&[task]).await;
                }
                return Ok(info);
            }
            let now = now_ms().max(task.started_at);
            let snap = build_updated_snapshot(
                session_id,
                bucket,
                &task,
                BgTaskStatus::Stopped,
                None,
                now,
                None,
            );
            (task, now, snap)
        };

        // 取消必须先成功落盘，否则返回错误且不篡改内存状态；若旧快照超限则降级裁剪元数据，绝不让 stop 被锁死。
        self.store
            .write_stop_snapshot(session_id.to_owned(), prospective)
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
        wait_commands(&[task]).await;
        Ok(info)
    }

    /// 停止并取消指定会话下的全部活跃后台任务与定时器，并回收任务表释放日志内存。
    pub async fn stop_for_session(&self, session_id: &str) {
        let io_lock = self.io_locks.get_or_create(session_id);
        let mut commands = Vec::new();
        let pending_gate = {
            let _io_guard = io_lock.lock().await;
            self.closed_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(session_id.to_owned());
            let removed_gate =
                take_and_cancel_session(&self.tasks, session_id, &mut commands).await;
            let wake_gate = removed_gate.or_else(|| self.wake_gates.get_existing(session_id));
            match wake_gate {
                Some(gate) if gate.try_lock().is_err() => Some(gate),
                _ => {
                    self.remove_session_snapshot(session_id).await;
                    None
                }
            }
        };
        // 若有在途唤醒，释放 io_lock 后严格按 wake_gate -> io_lock -> tasks 锁序等待并收尾，
        // 既避免与并发归档互相让锁活锁，又保证等待期间并发进入持久化的任务被一致清理。
        if let Some(gate) = pending_gate {
            let _wake = gate.lock().await;
            let _io_guard = io_lock.lock().await;
            let _ = take_and_cancel_session(&self.tasks, session_id, &mut commands).await;
            self.remove_session_snapshot(session_id).await;
        }
        self.emit_changed(session_id);
        wait_commands(&commands).await;
    }

    async fn remove_session_snapshot(&self, session_id: &str) {
        if let Err(err) = self
            .store
            .write_or_remove(session_id.to_owned(), None)
            .await
        {
            tracing::warn!(session_id, error = %err, "归档清理后台任务快照失败");
        }
    }

    async fn persist_and_insert(
        &self,
        session_id: &str,
        task: Arc<ManagedTask>,
    ) -> Result<(BgTaskInfo, Arc<Mutex<()>>), WorkspaceError> {
        let io_lock = self.io_locks.get_or_create(session_id);
        let _io_guard = io_lock.lock().await;

        let prospective = {
            if *self.stopping.borrow() {
                return Err(WorkspaceError::Io("Hub 正在停机，无法启动后台任务".into()));
            }
            if self.is_session_closed(session_id) {
                return Err(WorkspaceError::Io("会话已归档，无法启动后台任务".into()));
            }
            let guard = self.tasks.lock().await;
            check_capacity_locked(&guard, session_id)?;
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

        // 全程持有 io_lock 且所有插入都经此函数，写盘前的容量判定在此仍然成立。
        let mut guard = self.tasks.lock().await;
        let info = task.snapshot();
        let bucket = guard
            .entry(session_id.to_owned())
            .or_insert_with(|| SessionTasks::new(self.wake_gates.get_or_create(session_id)));
        bucket.items.push(task);
        Ok((info, Arc::clone(&bucket.wake_gate)))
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

    pub(crate) fn begin_shutdown(&self) {
        self.stopping.send_replace(true);
    }

    /// 同步出口不等待异步驱动，只封住新写入并等候已经提交给阻塞线程的原子替换。
    pub(crate) fn drain_snapshot_writes(&self) {
        self.store.close_writes();
    }

    /// 先停止任务驱动，再等待已交给阻塞线程的快照写入真正结束。
    pub async fn shutdown(&self) {
        self.begin_shutdown();
        self.stopping.closed().await;
        let store = self.store.clone();
        if let Err(err) = tokio::task::spawn_blocking(move || store.close_writes()).await {
            tracing::warn!(%err, "后台任务快照停机等待失败");
        }
        crate::workspace::keep_awake::KeepAwake::global().flush_if_idle();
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

#[cfg(test)]
mod durability_tests;

#[cfg(all(test, unix))]
mod reap_tests;
