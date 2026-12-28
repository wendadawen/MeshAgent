//! Hub 托管后台命令与定时唤醒引擎（零跨层依赖：完成后经回调通知上层唤醒对应会话）。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mesh_protocol::{BgTaskInfo, BgTaskKind, BgTaskStatus, Event, EventEnvelope};
use tokio::sync::{Mutex, broadcast, watch};

use crate::util::{KeyedLocks, lock_unpoisoned};
use crate::workspace::bg_util::build_shell_command;
use crate::workspace::traits::WorkspaceError;

mod clock;
mod delivery;
pub mod guard;
mod recovery;
mod retention;
mod store;
mod task;

use self::delivery::{ProcessGroupDropGuard, TaskCtx, stop_detached, wait_commands};
use self::retention::compact_timer_wakes_if_oversized;
use self::store::{
    PersistedTask, SNAPSHOT_VERSION, SessionSnapshot, SnapshotStore, is_valid_session_id,
};
#[cfg(test)]
use self::task::MAX_FINISHED_PER_SESSION;
use self::task::{
    CommandOutcome, ManagedTask, SessionTasks, SpawnReservations, SpawnSlotGuard, TaskEnd,
    TimerOutcome, build_updated_snapshot, check_capacity_locked, check_text_limit,
    prune_finished_locked, spawn_log_pump, take_and_cancel_session, wait_cancelled,
};

/// 后台任务完成或定时器触发后发往会话层的唤醒负载。
#[derive(Debug, Clone)]
pub struct BgWakeNotice {
    pub session_id: String,
    pub message: String,
}

/// 唤醒回调（由 `lib.rs` 注入，调用 `sessions.send_system_message`，严禁 `workspace` 反向依赖 `sessions`）。
type BgWakeCallback = Arc<
    dyn Fn(BgWakeNotice) -> futures_util::future::BoxFuture<'static, Result<(), String>>
        + Send
        + Sync,
>;

/// Hub 托管后台命令与定时唤醒管理器。
pub struct BackgroundTaskManager {
    store: SnapshotStore,
    tasks: Arc<Mutex<HashMap<String, SessionTasks>>>,
    /// 在途 `spawn_command` 并发名额预留表，防止启动外部 Shell 前击穿单会话运行上限。
    reserved_spawns: SpawnReservations,
    /// 已归档/关闭会话封禁集（在 `io_lock` 内置位与校验，阻止晚到 `spawn_command`/`bg_mcp` 重新落盘）。
    closed_sessions: Arc<StdMutex<HashSet<String>>>,
    /// 按会话隔离的唤醒闸门（弱引用自动回收，严格位于 `io_lock` 与 `tasks` 之前）。
    wake_gates: KeyedLocks,
    /// 按会话隔离的快照落盘锁（弱引用自动回收，严格位于 `wake_gate` 之后、`tasks` 之前）。
    io_locks: KeyedLocks,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
    on_wake: Arc<StdMutex<Option<BgWakeCallback>>>,
    // 每个驱动与重试协程持有订阅直到收尾结束，保证停机能等待所有在途提交。
    stopping: watch::Sender<bool>,
}

impl BackgroundTaskManager {
    pub fn new(ephemeral_tx: broadcast::Sender<EventEnvelope>, data_dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            store: SnapshotStore::new(&data_dir),
            tasks: Arc::new(Mutex::new(HashMap::new())),
            reserved_spawns: SpawnReservations::default(),
            closed_sessions: Arc::new(StdMutex::new(HashSet::new())),
            wake_gates: KeyedLocks::default(),
            io_locks: KeyedLocks::default(),
            ephemeral_tx,
            on_wake: Arc::new(StdMutex::new(None)),
            stopping: watch::channel(false).0,
        })
    }

    /// 取消归档会话时解除后台任务封禁。
    pub fn reopen_session(&self, session_id: &str) {
        lock_unpoisoned(&self.closed_sessions).remove(session_id);
    }

    pub(crate) fn is_session_closed(&self, session_id: &str) -> bool {
        lock_unpoisoned(&self.closed_sessions).contains(session_id)
    }

    /// 启动恢复：仅恢复有效未归档会话的持久化命令与定时器，并清理失效快照。
    pub async fn restore(self: &Arc<Self>, active_session_ids: &[String]) {
        recovery::restore_all(self, active_session_ids).await;
    }

    /// 注入任务完工唤醒回调（由 `lib.rs` 装配到 `SessionManager::send_system_message`）。
    pub fn set_wake_callback(&self, cb: BgWakeCallback) {
        *lock_unpoisoned(&self.on_wake) = Some(cb);
    }

    /// 返回当前存在运行中任务、在途启动名额或待投递唤醒通知的全部会话编号集合（供空闲休眠豁免检查）。
    pub async fn active_task_session_ids(&self) -> HashSet<String> {
        let mut active = self.reserved_spawns.active_session_ids();
        let guard = self.tasks.lock().await;
        for (session_id, bucket) in guard.iter() {
            if bucket
                .items
                .iter()
                .any(|task| task.is_running() || task.pending().is_some())
            {
                active.insert(session_id.clone());
            }
        }
        active
    }

    /// 返回当前运行中的后台命令、待触发定时器、在途启动名额及待投递唤醒总数。
    pub async fn active_task_count(&self) -> usize {
        let mut count = self.reserved_spawns.active_session_ids().len();
        let guard = self.tasks.lock().await;
        for bucket in guard.values() {
            count += bucket
                .items
                .iter()
                .filter(|task| task.is_running() || task.pending().is_some())
                .count();
        }
        count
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
        if !is_valid_session_id(session_id) {
            return Err(invalid_session_id(session_id));
        }
        self.ensure_accepting(session_id)?;
        if !tokio::fs::metadata(&cwd).await.is_ok_and(|m| m.is_dir()) {
            return Err(WorkspaceError::NotFound(format!(
                "工作目录不存在: {}",
                cwd.display()
            )));
        }
        // 在启动系统进程前先订阅停机并原子校验归档/停机状态与预留并发名额，避免超限或归档后仍拉起外部 Shell。
        let mut stopping = self.stopping.subscribe();
        let slot = self.reserve_spawn_slot(session_id).await?;
        let mut proc_cmd = build_shell_command(&cmd_text, &cwd);
        proc_cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = proc_cmd
            .spawn()
            .map_err(|err| WorkspaceError::Io(format!("启动后台命令失败: {err}")))?;
        let pid = child.id();
        // 入表前若 Future 被取消，同步强杀整个进程组，防止泄漏孤儿孙进程（BUG-942）。
        let mut group_guard = pid.map(ProcessGroupDropGuard::new);
        let pid_start = match pid {
            Some(id) => mesh_execution::start_identity(id).await,
            None => None,
        };
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());

        let (task, mut cancel_rx) =
            ManagedTask::new(BgTaskKind::Command, name, cmd_text, pid, pid_start, None);
        let (info, wake_gate) = match self
            .persist_and_insert_with_slot(session_id, Arc::clone(&task), Some(slot))
            .await
        {
            Ok(inserted) => inserted,
            Err(err) => {
                // V50-241: 保持进程组守卫武装直到 terminate 完成，避免宽限期内被取消导致孙进程泄漏。
                mesh_execution::terminate(&mut child).await;
                if let Some(mut g) = group_guard.take() {
                    g.disarm();
                }
                return Err(err);
            }
        };
        if let Some(mut g) = group_guard.take() {
            g.disarm();
        }
        self.emit_changed(session_id);

        let out_pump = stdout.map(|out| spawn_log_pump(out, Arc::clone(&task)));
        let err_pump = stderr.map(|err| spawn_log_pump(err, Arc::clone(&task)));

        let mgr = Arc::clone(self);
        let sid = session_id.to_owned();
        let task_run = Arc::clone(&task);
        tokio::spawn(async move {
            let (outcome, mut descendants) = task::wait_child_with_pre_reap_group(
                &mut child,
                pid,
                &mut cancel_rx,
                &mut stopping,
            )
            .await;
            let _ = task::drain_log_pumps([out_pump, err_pump]).await;
            if matches!(outcome, CommandOutcome::Exited(_)) {
                // V50-1008: drain_log_pumps 宽限期内可能派生新后代，回收前再补做一次快照合并。
                let late = task::snapshot_group_descendants(pid).await;
                for item in late {
                    if !descendants.contains(&item) {
                        descendants.push(item);
                    }
                }
                if !descendants.is_empty() {
                    task::reap_verified_descendants(pid, &descendants).await;
                }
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
        if !(1..=86_400).contains(&delay_secs) {
            return Err(WorkspaceError::InvalidPath(
                "定时唤醒延迟必须为 1..=86400 秒".into(),
            ));
        }
        self.schedule_timer_duration(session_id, name, Duration::from_secs(delay_secs), prompt)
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
            return Err(invalid_session_id(session_id));
        }

        let stopping = self.stopping.subscribe();
        let (task, cancel_rx) =
            ManagedTask::new(BgTaskKind::Timer, name, text, None, None, Some(delay));
        let (info, wake_gate) = self
            .persist_and_insert_with_slot(session_id, Arc::clone(&task), None)
            .await?;
        self.emit_changed(session_id);
        self.spawn_timer_driver(session_id.to_owned(), task, wake_gate, cancel_rx, stopping);
        Ok(info)
    }

    /// 定时器驱动：进程内新建任务使用单调截止点，重启恢复任务回退墙钟 `fire_at`，到点、取消、停机三者互斥收尾。
    fn spawn_timer_driver(
        self: &Arc<Self>,
        sid: String,
        task_run: Arc<ManagedTask>,
        wake_gate: Arc<Mutex<()>>,
        mut cancel_rx: watch::Receiver<bool>,
        mut stopping: watch::Receiver<bool>,
    ) {
        let (mono_deadline, fire_at) = (task_run.mono_deadline, task_run.fire_at);
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            let outcome = tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel_rx) => TimerOutcome::Cancelled,
                _ = wait_cancelled(&mut stopping) => TimerOutcome::Shutdown,
                _ = clock::wait_timer(mono_deadline, fire_at) => TimerOutcome::Fired,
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
        out.sort_by_key(|t| {
            (
                t.status != BgTaskStatus::Running,
                std::cmp::Reverse(t.started_at),
            )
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
        Ok(lock_unpoisoned(&task.state)
            .log
            .text_and_truncated(max_chars.clamp(1, 65_536)))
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
        lock_unpoisoned(&task.state).log.append_line(line);
        Ok(())
    }

    pub async fn stop(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Result<BgTaskInfo, WorkspaceError> {
        stop_detached(
            self.store.clone(),
            Arc::clone(&self.tasks),
            self.io_locks.get_or_create(session_id),
            self.ephemeral_tx.clone(),
            session_id.to_owned(),
            task_id.to_owned(),
        )
        .await
    }

    /// 停止并取消指定会话下的全部活跃后台任务与定时器，并回收任务表释放日志内存。
    pub async fn stop_for_session(&self, session_id: &str) {
        let io_lock = self.io_locks.get_or_create(session_id);
        let mut commands = Vec::new();
        let pending_gate = {
            let _io_guard = io_lock.lock().await;
            lock_unpoisoned(&self.closed_sessions).insert(session_id.to_owned());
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
        // 若有在途唤醒，释放 io_lock 后严格按 wake_gate -> io_lock -> tasks 锁序等待并收尾；
        // 复核 closed_sessions，避免与并发 reopen_session 竞态误杀重开会话的新任务（BUG-036）。
        let mut reopened = false;
        if let Some(gate) = pending_gate {
            let _wake = gate.lock().await;
            let _io_guard = io_lock.lock().await;
            if self.is_session_closed(session_id) {
                let _ = take_and_cancel_session(&self.tasks, session_id, &mut commands).await;
                self.remove_session_snapshot(session_id).await;
            } else {
                reopened = true;
            }
        }
        if !reopened {
            self.emit_changed(session_id);
        }
        wait_commands(&commands).await;
        drop(io_lock);
        self.io_locks.prune(session_id);
        self.wake_gates.prune(session_id);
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

    fn ensure_accepting(&self, session_id: &str) -> Result<(), WorkspaceError> {
        if *self.stopping.borrow() {
            return Err(WorkspaceError::Io("Hub 正在停机，无法启动后台任务".into()));
        }
        if self.is_session_closed(session_id) {
            return Err(WorkspaceError::Io("会话已归档，无法启动后台任务".into()));
        }
        Ok(())
    }

    async fn reserve_spawn_slot(&self, session_id: &str) -> Result<SpawnSlotGuard, WorkspaceError> {
        let guard = self.tasks.lock().await;
        self.ensure_accepting(session_id)?;
        check_capacity_locked(&guard, session_id, self.reserved_spawns.count(session_id))?;
        Ok(self.reserved_spawns.reserve(session_id))
    }

    async fn persist_and_insert_with_slot(
        &self,
        session_id: &str,
        task: Arc<ManagedTask>,
        slot: Option<SpawnSlotGuard>,
    ) -> Result<(BgTaskInfo, Arc<Mutex<()>>), WorkspaceError> {
        let io_lock = self.io_locks.get_or_create(session_id);
        let io_guard = io_lock.lock_owned().await;

        let (prospective, rollback_snap) = {
            self.ensure_accepting(session_id)?;
            let guard = self.tasks.lock().await;
            let other_reserved = self
                .reserved_spawns
                .count(session_id)
                .saturating_sub(usize::from(slot.is_some()));
            check_capacity_locked(&guard, session_id, other_reserved)?;
            let mut prev: Vec<PersistedTask> = guard
                .get(session_id)
                .map(|b| b.items.iter().map(|t| t.to_persisted()).collect())
                .unwrap_or_default();
            let mut tasks = prev.clone();
            tasks.push(task.to_persisted());
            compact_timer_wakes_if_oversized(&mut tasks);
            let prev_snap = (!prev.is_empty()).then(|| {
                compact_timer_wakes_if_oversized(&mut prev);
                SessionSnapshot {
                    version: SNAPSHOT_VERSION,
                    session_id: session_id.to_owned(),
                    tasks: prev,
                }
            });
            (
                SessionSnapshot {
                    version: SNAPSHOT_VERSION,
                    session_id: session_id.to_owned(),
                    tasks,
                },
                prev_snap,
            )
        };

        // V50-708/V50-122: 将 write_or_remove 与取消回滚/内存入表绑定在同一独立任务且全程持有 io_guard，
        // 确保 spawn_blocking 写盘完成前绝不释放 io_guard，彻底消除与回滚覆写之间的竞态窗口。
        let store = self.store.clone();
        let tasks_map = Arc::clone(&self.tasks);
        let new_wake_gate = self.wake_gates.get_or_create(session_id);
        let sid = session_id.to_owned();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _io_guard = io_guard;
            if let Err(err) = store.write_or_remove(sid.clone(), Some(prospective)).await {
                let _ = tx.send(Err(WorkspaceError::Io(format!(
                    "持久化后台任务失败: {err}"
                ))));
                return;
            }
            if tx.is_closed() {
                if let Err(err) = store.write_or_remove(sid.clone(), rollback_snap).await {
                    tracing::warn!(session_id = %sid, error = %err, "取消回滚清理后台任务快照失败");
                }
                return;
            }
            let mut guard = tasks_map.lock().await;
            task.arm_keep_awake();
            let info = task.snapshot();
            let bucket = guard
                .entry(sid)
                .or_insert_with(|| SessionTasks::new(new_wake_gate));
            bucket.items.push(task);
            if let Some(s) = slot {
                s.release();
            }
            let gate = Arc::clone(&bucket.wake_gate);
            drop(guard);
            let _ = tx.send(Ok((info, gate)));
        });
        rx.await
            .map_err(|_| WorkspaceError::Io("持久化后台任务协程异常中断".into()))?
    }

    #[cfg(test)]
    async fn ensure_capacity(&self, session_id: &str) -> Result<(), WorkspaceError> {
        let guard = self.tasks.lock().await;
        check_capacity_locked(&guard, session_id, self.reserved_spawns.count(session_id))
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
            .ok_or_else(|| WorkspaceError::TaskNotFound(format!("未找到后台任务: {task_id}")))
    }

    fn emit_changed(&self, session_id: &str) {
        let _ = self.ephemeral_tx.send(EventEnvelope {
            seq: 0,
            ts: crate::util::now_ms(),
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

fn invalid_session_id(session_id: &str) -> WorkspaceError {
    WorkspaceError::InvalidPath(format!("非法会话编号: {session_id}"))
}

#[cfg(test)]
mod durability_tests;
#[cfg(all(test, unix))]
mod reap_tests;
#[cfg(test)]
#[path = "bg_tasks/recovery_tests.rs"]
mod recovery_tests;
#[cfg(test)]
#[path = "bg_tasks/retention_tests.rs"]
mod retention_tests;
#[cfg(test)]
#[path = "bg_tasks_tests.rs"]
mod tests;
