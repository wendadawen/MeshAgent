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
mod resume;
mod retention;
mod store;
mod task;

use self::delivery::{PendingDriver, TaskCtx, stop_detached, wait_commands};
use self::retention::compact_timer_wakes_if_oversized;
pub use self::store::ResumeTicket;
use self::store::{
    PersistedTask, SNAPSHOT_VERSION, SessionSnapshot, SnapshotStore, is_valid_session_id,
};
#[cfg(test)]
use self::task::MAX_FINISHED_PER_SESSION;
use self::task::{
    CommandOutcome, ManagedTask, SessionTasks, SnapshotUpdate, SpawnReservations, SpawnSlotGuard,
    TaskEnd, TimerOutcome, build_updated_snapshot, check_capacity_locked, check_text_limit,
    prune_finished_locked, spawn_log_pump, take_and_cancel_session, wait_cancelled,
};

/// 停机时等待在途后台任务驱动收尾的上限（须显著低于外层 16s 停机总预算）。
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// 后台任务完成或定时器触发后发往会话层的唤醒负载。
#[derive(Debug, Clone)]
pub struct BgWakeNotice {
    pub session_id: String,
    pub message: String,
    pub dispatch_id: Option<String>,
    /// 非空表示这是一次自动继续，`message` 不使用。
    pub resume: Option<ResumeTicket>,
}

/// 唤醒回调（由 `lib.rs` 注入，调用 `sessions.send_system_message`，严禁 `workspace` 反向依赖 `sessions`）。
type BgWakeCallback = Arc<
    dyn Fn(BgWakeNotice) -> futures_util::future::BoxFuture<'static, Result<(), String>>
        + Send
        + Sync,
>;

type DispatchSource =
    Arc<dyn Fn(String) -> futures_util::future::BoxFuture<'static, Option<String>> + Send + Sync>;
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
    dispatch_source: std::sync::OnceLock<DispatchSource>,
    // 每个驱动与重试协程持有订阅直到收尾结束，保证停机能等待所有在途提交。
    stopping: watch::Sender<bool>,
}

/// 单个会话的后台负载。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct BgLoad {
    /// 未结束的命令、待触发定时器与待送达结果。
    pub(crate) active: usize,
    /// 其中 Hub 重启会中断的运行中命令。
    pub(crate) commands: usize,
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
            dispatch_source: Default::default(),
            stopping: watch::channel(false).0,
        })
    }

    pub(crate) fn set_dispatch_source(&self, source: DispatchSource) {
        let _ = self.dispatch_source.set(source);
    }

    pub(crate) async fn waiting_for_dispatch(&self, sid: &str, turn_id: &str) -> bool {
        self.tasks.lock().await.get(sid).is_some_and(|b| {
            b.items.iter().any(|t| {
                let state = lock_unpoisoned(&t.state);
                state.resume.is_none()
                    && state.dispatch_id.as_deref() == Some(turn_id)
                    && (state.status == BgTaskStatus::Running || state.wake_pending.is_some())
            })
        })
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

    /// 返回当前会被 Hub 重启中断的运行中后台命令总数（含在途启动名额；持久化定时器与待投递唤醒重启后自动恢复）。
    pub async fn active_task_count(&self) -> usize {
        let guard = self.tasks.lock().await;
        self.command_count(&guard)
    }

    /// 与 reserve_spawn_slot 共用任务锁，启动名额和已启动命令在同一临界区核对。
    pub(crate) fn stop_if_idle(&self, commit: impl FnOnce() -> bool) -> bool {
        let Ok(guard) = self.tasks.try_lock() else {
            return false;
        };
        if self.command_count(&guard) != 0 || !commit() {
            return false;
        }
        self.begin_shutdown();
        true
    }

    fn command_count(&self, guard: &HashMap<String, SessionTasks>) -> usize {
        let mut count = self.reserved_spawns.total_count();
        for bucket in guard.values() {
            count += bucket
                .items
                .iter()
                .filter(|task| task.kind == BgTaskKind::Command && task.is_running())
                .count();
        }
        count
    }

    /// 批量统计指定会话的后台负载（含在途启动名额）。
    pub(crate) async fn loads<'a>(
        &self,
        session_ids: impl Iterator<Item = &'a str>,
    ) -> HashMap<String, BgLoad> {
        let guard = self.tasks.lock().await;
        session_ids
            .filter_map(|sid| {
                let starting = self.reserved_spawns.count(sid);
                let mut load = BgLoad {
                    active: starting,
                    commands: starting,
                };
                for task in guard.get(sid).iter().flat_map(|bucket| &bucket.items) {
                    // 自动继续是会话自身的等待，不算后台任务。
                    if lock_unpoisoned(&task.state).resume.is_some() {
                        continue;
                    }
                    let running = task.is_running();
                    load.active += usize::from(running || task.pending().is_some());
                    load.commands += usize::from(running && task.kind == BgTaskKind::Command);
                }
                (load.active > 0).then(|| (sid.to_owned(), load))
            })
            .collect()
    }

    /// 订阅任务变化；事件只带会话编号，负载由订阅方另行读取。
    pub(crate) fn subscribe_changes(&self) -> broadcast::Receiver<EventEnvelope> {
        self.ephemeral_tx.subscribe()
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
        let stopping = self.stopping.subscribe();
        let slot = self
            .reserve_spawn_slot(session_id, notify_on_finish)
            .await?;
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
        let group_guard = mesh_execution::ProcessGroupGuard::new(pid);
        let pid_start = match pid {
            Some(id) => mesh_execution::start_identity(id).await,
            None => None,
        };
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());

        let (task, cancel_rx) =
            ManagedTask::new(BgTaskKind::Command, name, cmd_text, pid, pid_start, None);
        if notify_on_finish {
            // 命令运行期间先保存意外中断通知，正常退出时由最终结果替换。
            lock_unpoisoned(&task.state).wake_pending = Some(format!(
                "[后台任务中断] 「{}」（task_id: {}），Hub 已停止。",
                task.name, task.id
            ));
        }
        let driver = PendingDriver::Command(Box::new(delivery::CommandDriverSpec {
            mgr: Arc::clone(self),
            child,
            group_guard,
            pid,
            stdout,
            stderr,
            cancel_rx,
            stopping,
            notify_on_finish,
        }));
        self.persist_and_insert_with_slot(session_id, task, Some(slot), driver)
            .await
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
        self.schedule_timer_task(session_id, name, delay, &prompt, None)
            .await
    }

    async fn schedule_timer_task(
        self: &Arc<Self>,
        session_id: &str,
        name: Option<String>,
        delay: Duration,
        prompt: &str,
        resume: Option<ResumeTicket>,
    ) -> Result<BgTaskInfo, WorkspaceError> {
        check_text_limit(prompt)?;
        let text = prompt.trim().to_owned();
        if text.is_empty() {
            return Err(WorkspaceError::InvalidPath("定时唤醒内容不能为空".into()));
        }
        if !is_valid_session_id(session_id) {
            return Err(invalid_session_id(session_id));
        }

        let stopping = self.stopping.subscribe();
        let boot_deadline = clock::boot_deadline_for(delay);
        let (task, cancel_rx) =
            ManagedTask::new(BgTaskKind::Timer, name, text, None, None, Some(delay));
        lock_unpoisoned(&task.state).resume = resume;
        let driver = PendingDriver::Timer {
            mgr: Arc::clone(self),
            boot_deadline,
            cancel_rx,
            stopping,
        };
        self.persist_and_insert_with_slot(session_id, task, None, driver)
            .await
    }

    /// 命令驱动：监控子进程退出/取消、排空日志泵、复核并清理遗留后代，最后提交终态并按需唤醒。
    fn spawn_command_driver(
        self: &Arc<Self>,
        sid: String,
        task_run: Arc<ManagedTask>,
        wake_gate: Arc<Mutex<()>>,
        spec: delivery::CommandDriverSpec,
    ) {
        let delivery::CommandDriverSpec {
            mut child,
            pid,
            stdout,
            stderr,
            mut cancel_rx,
            mut stopping,
            notify_on_finish,
            ..
        } = spec;
        let out_pump = stdout.map(|out| spawn_log_pump(out, Arc::clone(&task_run)));
        let err_pump = stderr.map(|err| spawn_log_pump(err, Arc::clone(&task_run)));
        let mgr = Arc::clone(self);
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
    }

    /// 定时器驱动：进程内新建任务优先使用含休眠单调截止点 `boot_deadline`，重启恢复任务回退墙钟 `fire_at`。
    fn spawn_timer_driver(
        self: &Arc<Self>,
        sid: String,
        task_run: Arc<ManagedTask>,
        boot_deadline: Option<u64>,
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
                _ = clock::wait_timer(boot_deadline, mono_deadline, fire_at) => TimerOutcome::Fired,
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
        // 自动继续的定时器由会话管理，不进任务列表。
        let mut out: Vec<BgTaskInfo> = bucket
            .items
            .iter()
            .filter(|t| lock_unpoisoned(&t.state).resume.is_none())
            .map(|t| t.snapshot())
            .collect();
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

    /// Agent 主动读取日志。已结束命令的结果此刻已交到它手里，不再另发完工提醒。
    pub(super) async fn read_log_as_agent(
        &self,
        session_id: &str,
        task_id: &str,
        max_chars: usize,
    ) -> Result<(BgTaskInfo, String, bool), WorkspaceError> {
        let task = self.find_task(session_id, task_id).await?;
        let (log, truncated) = self.read_log(session_id, task_id, max_chars).await?;
        let acknowledged = task.kind == BgTaskKind::Command && !task.is_running() && {
            lock_unpoisoned(&task.state).wake_pending.take().is_some()
        };
        if acknowledged && !self.flush_pending(session_id, &task).await {
            tracing::warn!(session_id, task_id, "任务结果已读取，提醒撤销未能保存");
        }
        Ok((task.snapshot(), log, truncated))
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
            self.wake_gates.get_or_create(session_id),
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

    #[cfg(test)]
    async fn ensure_capacity(&self, session_id: &str) -> Result<(), WorkspaceError> {
        let guard = self.tasks.lock().await;
        check_capacity_locked(
            &guard,
            session_id,
            self.reserved_spawns.count(session_id),
            self.reserved_spawns.wakes(session_id),
            true,
        )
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

    /// 先停止任务驱动（有界超时防单任务阻塞整个停机预算），再等待已交给阻塞线程的快照写入真正结束。
    pub async fn shutdown(&self) {
        self.begin_shutdown();
        if tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, self.stopping.closed())
            .await
            .is_err()
        {
            tracing::warn!(
                timeout_secs = SHUTDOWN_DRAIN_TIMEOUT.as_secs(),
                "等待后台任务驱动停机收尾超时"
            );
        }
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
