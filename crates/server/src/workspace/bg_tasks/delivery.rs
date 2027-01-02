//! 任务终态与唤醒投递分开提交；会话级闸门确保归档返回后不再调用会话层。
use super::clock::now_ms;
use super::task::TaskEnd;
use super::*;

/// 合并提醒的总字数上限，超出的留到下一条。
const MAX_WAKE_BATCH_CHARS: usize = 12_000;

/// 收尾提交所需的任务上下文：所属会话、任务本身与该会话的唤醒闸门。
pub(super) struct TaskCtx<'a> {
    pub(super) session_id: &'a str,
    pub(super) task: &'a Arc<ManagedTask>,
    pub(super) wake_gate: &'a Arc<Mutex<()>>,
}

/// 驱动退出时释放取消订阅；只在释放会话锁后等待，整批共享同一个时限。
pub(super) async fn wait_commands(tasks: &[Arc<ManagedTask>]) {
    let wait = async {
        for task in tasks {
            if task.kind == BgTaskKind::Command
                && crate::util::lock_unpoisoned(&task.state).pid.is_some()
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

impl BackgroundTaskManager {
    /// 取消归档会话时解除后台任务封禁。
    pub fn reopen_session(&self, session_id: &str) {
        lock_unpoisoned(&self.closed_sessions).remove(session_id);
    }

    pub(crate) fn is_session_closed(&self, session_id: &str) -> bool {
        lock_unpoisoned(&self.closed_sessions).contains(session_id)
    }

    pub(super) async fn remove_session_snapshot(&self, session_id: &str) {
        if let Err(err) = self
            .store
            .write_or_remove(session_id.to_owned(), None)
            .await
        {
            tracing::warn!(session_id, error = %err, "归档清理后台任务快照失败");
        }
    }

    pub(super) fn ensure_accepting(&self, session_id: &str) -> Result<(), WorkspaceError> {
        if *self.stopping.borrow() {
            return Err(WorkspaceError::Io("Hub 正在停机，无法启动后台任务".into()));
        }
        if self.is_session_closed(session_id) {
            return Err(WorkspaceError::Io("会话已归档，无法启动后台任务".into()));
        }
        Ok(())
    }

    pub(super) async fn reserve_spawn_slot(
        &self,
        session_id: &str,
        notify: bool,
    ) -> Result<SpawnSlotGuard, WorkspaceError> {
        let guard = self.tasks.lock().await;
        self.ensure_accepting(session_id)?;
        check_capacity_locked(
            &guard,
            session_id,
            self.reserved_spawns.count(session_id),
            self.reserved_spawns.wakes(session_id),
            notify,
        )?;
        Ok(self.reserved_spawns.reserve(session_id, notify))
    }

    /// 持久写入、原子入表并同步拉起驱动协程（调用方在任意取消点退出都不会泄漏幽灵任务、防休眠租约或孤儿进程）。
    pub(super) async fn persist_and_insert_with_slot(
        &self,
        session_id: &str,
        task: Arc<ManagedTask>,
        slot: Option<SpawnSlotGuard>,
        mut driver: PendingDriver,
    ) -> Result<BgTaskInfo, WorkspaceError> {
        if !matches!(&driver, PendingDriver::Command(spec) if !spec.notify_on_finish)
            && let Some(source) = self.dispatch_source.get()
        {
            let dispatch_id = source(session_id.to_owned()).await;
            crate::util::lock_unpoisoned(&task.state).dispatch_id = dispatch_id;
        }
        let io_lock = self.io_locks.get_or_create(session_id);
        let io_guard = io_lock.lock_owned().await;

        let (prospective, rollback_snap) = {
            if let Err(err) = self.ensure_accepting(session_id) {
                driver.abort_before_start().await;
                return Err(err);
            }
            let guard = self.tasks.lock().await;
            let other_reserved = self
                .reserved_spawns
                .count(session_id)
                .saturating_sub(usize::from(slot.is_some()));
            let notify = task.needs_wake_slot();
            let wakes = self
                .reserved_spawns
                .wakes(session_id)
                .saturating_sub(usize::from(slot.is_some() && notify));
            if let Err(err) =
                check_capacity_locked(&guard, session_id, other_reserved, wakes, notify)
            {
                drop(guard);
                driver.abort_before_start().await;
                return Err(err);
            }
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

        let store = self.store.clone();
        let tasks_map = Arc::clone(&self.tasks);
        let new_wake_gate = self.wake_gates.get_or_create(session_id);
        let sid = session_id.to_owned();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Err(err) = store.write_or_remove(sid.clone(), Some(prospective)).await {
                driver.abort_before_start().await;
                let _ = tx.send(Err(WorkspaceError::Io(format!(
                    "持久化后台任务失败: {err}"
                ))));
                return;
            }
            let ctx = PendingInsert {
                store: &store,
                tasks_map: &tasks_map,
                sid,
                task,
                new_wake_gate,
                slot,
                rollback_snap,
                driver,
                io_guard,
            };
            finalize_insert_or_rollback(ctx, tx).await;
        });
        rx.await
            .map_err(|_| WorkspaceError::Io("持久化后台任务协程异常中断".into()))?
    }

    pub(super) async fn finish_and_notify(self: &Arc<Self>, ctx: TaskCtx<'_>, end: TaskEnd) {
        let TaskCtx {
            session_id,
            task,
            wake_gate,
        } = ctx;
        if !end.persist {
            task.mark_shutdown();
            return;
        }
        let io_lock = self.io_locks.get_or_create(session_id);
        #[cfg(test)]
        task.due_commit_entered
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let io_guard = io_lock.lock().await;
        let finished_at = now_ms().max(task.started_at);
        let pending = task.wake_message(&end, finished_at);
        let TaskEnd {
            status,
            exit_code,
            log_note,
            ..
        } = end;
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
            build_updated_snapshot(
                session_id,
                bucket,
                task,
                SnapshotUpdate {
                    status,
                    exit_code,
                    finished_at,
                    wake_pending: pending.clone(),
                    log_note,
                },
            )
        };
        let (status, note, pending, persisted) = match self
            .store
            .write_or_remove(session_id.to_owned(), Some(prospective))
            .await
        {
            Ok(()) => (status, log_note, pending, true),
            Err(err) => {
                tracing::warn!(session_id, task_id = %task.id, %err, "后台任务终态落盘失败，标记未送达并跳过唤醒");
                (
                    BgTaskStatus::Failed,
                    Some("[状态落盘失败] 任务已结束，但结果未能持久化且未发送唤醒通知。"),
                    pending,
                    false,
                )
            }
        };
        let needs_delivery = pending.is_some();
        {
            let mut guard = self.tasks.lock().await;
            if !task.finish_with_note(status, exit_code, finished_at, note, pending) {
                return;
            }
            prune_finished_locked(&mut guard, session_id, Some(task));
        }
        drop(io_guard);
        self.emit_changed(session_id);
        // 终态落盘与内存提交完成后再获取唤醒闸门投递，避免慢唤醒阻塞同会话已退出命令收尾（BUG-415）。
        if needs_delivery && !self.is_session_closed(session_id) {
            let _wake = wake_gate.lock().await;
            if !self.is_session_closed(session_id) {
                self.deliver_pending(session_id, task, wake_gate, persisted)
                    .await;
            }
        }
    }

    /// 调用者持有 wake_gate，但投递与重试退避期间均不持有 io_lock 或全局表锁。
    pub(super) async fn deliver_pending(
        self: &Arc<Self>,
        sid: &str,
        task: &Arc<ManagedTask>,
        gate: &Arc<Mutex<()>>,
        mut persisted: bool,
    ) {
        let mut acknowledged = false;
        if persisted && self.try_delivery(sid, task, &mut acknowledged).await {
            return;
        }
        let mgr = Arc::downgrade(self);
        let mut stop = self.stopping.subscribe();
        let sid = sid.to_owned();
        let gate = Arc::clone(gate);
        let task = Arc::downgrade(task);
        tokio::spawn(async move {
            let mut backoff = Duration::from_secs(1);
            loop {
                tokio::select! {
                    _ = stop.wait_for(|&stopped| stopped) => return,
                    _ = tokio::time::sleep(backoff) => {}
                }
                let _wake = gate.lock().await;
                let (Some(mgr), Some(task)) = (mgr.upgrade(), task.upgrade()) else {
                    return;
                };
                if !persisted {
                    persisted = mgr.flush_pending(&sid, &task).await;
                }
                if persisted && mgr.try_delivery(&sid, &task, &mut acknowledged).await {
                    return;
                }
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
        });
    }

    // 收到确认后若仅回写失败，下次只重试落盘，不在本次运行期间重复唤醒。
    async fn try_delivery(
        &self,
        sid: &str,
        task: &Arc<ManagedTask>,
        acknowledged: &mut bool,
    ) -> bool {
        if !*acknowledged {
            let dispatch_id = lock_unpoisoned(&task.state).dispatch_id.clone();
            // 会话忙时攒下的提醒合成一条，避免逐条各跑一轮。不同派工的提醒分开送。
            let resume = lock_unpoisoned(&task.state).resume.clone();
            let (batch, message) = {
                let guard = self.tasks.lock().await;
                let Some(bucket) = guard
                    .get(sid)
                    .filter(|b| b.items.iter().any(|t| Arc::ptr_eq(t, task)))
                else {
                    return true;
                };
                let Some(first) = task.pending().filter(|_| !task.is_running()) else {
                    return true;
                };
                let (mut batch, mut message) = (vec![Arc::clone(task)], first);
                let mut chars = message.chars().count();
                for other in &bucket.items {
                    if Arc::ptr_eq(other, task)
                        || resume.is_some()
                        || other.is_running()
                        || lock_unpoisoned(&other.state).resume.is_some()
                        || lock_unpoisoned(&other.state).dispatch_id != dispatch_id
                    {
                        continue;
                    }
                    let Some(text) = other.pending() else {
                        continue;
                    };
                    chars += text.chars().count();
                    if chars > MAX_WAKE_BATCH_CHARS {
                        break;
                    }
                    message.push_str("\n\n");
                    message.push_str(&text);
                    batch.push(Arc::clone(other));
                }
                (batch, message)
            };
            let cb = crate::util::lock_unpoisoned(&self.on_wake).clone();
            let mut stopping = self.stopping.subscribe();
            let result = match cb {
                Some(cb) => tokio::select! {
                    biased;
                    _ = stopping.wait_for(|&stopped| stopped) => return true,
                    result = async { cb(BgWakeNotice { session_id: sid.to_owned(), message, dispatch_id, resume }).await } => result,
                },
                None => Err("尚未装配会话唤醒回调".into()),
            };
            if let Err(err) = result {
                tracing::warn!(session_id = sid, task_id = %task.id, %err, "后台任务唤醒未获确认，保留待投递状态并重试");
                return false;
            }
            *acknowledged = true;
            // 回调确认后禁止撤回，后续快照也应反映已送达。
            for sent in &batch {
                lock_unpoisoned(&sent.state).wake_pending = None;
            }
            self.emit_changed(sid);
        }
        self.flush_pending(sid, task).await
    }
    pub(super) async fn flush_pending(&self, sid: &str, task: &Arc<ManagedTask>) -> bool {
        let io_lock = self.io_locks.get_or_create(sid);
        let _io = io_lock.lock().await;
        let snapshot = {
            let guard = self.tasks.lock().await;
            let Some(bucket) = guard
                .get(sid)
                .filter(|b| b.items.iter().any(|t| Arc::ptr_eq(t, task)))
            else {
                return true;
            };
            let mut tasks: Vec<_> = bucket.items.iter().map(|t| t.to_persisted()).collect();
            task::prune_persisted_tasks(&mut tasks);
            super::retention::compact_timer_wakes_if_oversized(&mut tasks);
            SessionSnapshot {
                version: SNAPSHOT_VERSION,
                session_id: sid.to_owned(),
                tasks,
            }
        };
        if let Err(err) = self
            .store
            .write_or_remove(sid.to_owned(), Some(snapshot))
            .await
        {
            tracing::warn!(session_id = sid, task_id = %task.id, %err, "稍后重试回写唤醒快照");
            return false;
        }
        let mut guard = self.tasks.lock().await;
        prune_finished_locked(&mut guard, sid, None);

        true
    }
}

/// 独立执行的取消逻辑，避免调用方在落盘时取消后盘/内存状态分裂（BUG-363）。
pub(super) async fn stop_detached(
    store: SnapshotStore,
    tasks: Arc<Mutex<HashMap<String, SessionTasks>>>,
    io_lock: Arc<Mutex<()>>,
    wake_gate: Arc<Mutex<()>>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
    session_id: String,
    task_id: String,
) -> Result<BgTaskInfo, WorkspaceError> {
    let wake = wake_gate.lock_owned().await;
    let io_guard = io_lock.lock_owned().await;

    let (task, finished_at, prospective) = {
        let guard = tasks.lock().await;
        let bucket = guard
            .get(&session_id)
            .ok_or_else(|| WorkspaceError::TaskNotFound(format!("未找到后台任务: {task_id}")))?;
        let task = bucket
            .items
            .iter()
            .find(|t| t.id == task_id)
            .cloned()
            .ok_or_else(|| WorkspaceError::TaskNotFound(format!("未找到后台任务: {task_id}")))?;
        if !task.is_running() && !(task.kind == BgTaskKind::Timer && task.pending().is_some()) {
            let info = task.snapshot();
            drop(guard);
            drop(io_guard);
            drop(wake);
            if info.status == BgTaskStatus::Stopped {
                wait_commands(&[task]).await;
            }
            return Ok(info);
        }
        let now = now_ms().max(task.started_at);
        let snap = build_updated_snapshot(
            &session_id,
            bucket,
            &task,
            SnapshotUpdate {
                status: BgTaskStatus::Stopped,
                exit_code: None,
                finished_at: now,
                wake_pending: None,
                log_note: None,
            },
        );
        (task, now, snap)
    };

    // 仅将写盘与落盘成功后的内存提交绑定在独立任务内，兼顾首轮同步拿锁与取消不分裂（BUG-363）。
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _io_guard = io_guard;
        if let Err(err) = store
            .write_or_remove(session_id.clone(), Some(prospective))
            .await
        {
            let _ = tx.send(Err(WorkspaceError::Io(format!(
                "持久化取消状态失败: {err}"
            ))));
            return;
        }
        let (info, transitioned) = {
            let mut guard = tasks.lock().await;
            let still_present = guard
                .get(&session_id)
                .is_some_and(|b| b.items.iter().any(|t| Arc::ptr_eq(t, &task)));
            let ok = still_present && task.cancel_running(finished_at);
            if ok {
                prune_finished_locked(&mut guard, &session_id, Some(&task));
            }
            (task.snapshot(), ok)
        };
        drop(_io_guard);
        drop(wake);

        if transitioned {
            let _ = ephemeral_tx.send(EventEnvelope {
                seq: 0,
                ts: crate::util::now_ms(),
                session_id: Some(session_id),
                event: Event::BgTasksChanged,
            });
        }
        wait_commands(&[task]).await;
        let _ = tx.send(Ok(info));
    });
    rx.await
        .map_err(|_| WorkspaceError::Io("后台任务停止协程异常中断".into()))?
}

/// 命令型后台任务驱动启动参数（结构体封装避免多参数传参）。
pub(super) struct CommandDriverSpec {
    pub(super) mgr: Arc<BackgroundTaskManager>,
    pub(super) child: tokio::process::Child,
    pub(super) group_guard: mesh_execution::ProcessGroupGuard,
    pub(super) pid: Option<u32>,
    pub(super) stdout: Option<tokio::process::ChildStdout>,
    pub(super) stderr: Option<tokio::process::ChildStderr>,
    pub(super) cancel_rx: watch::Receiver<bool>,
    pub(super) stopping: watch::Receiver<bool>,
    pub(super) notify_on_finish: bool,
}

/// 待随原子入表一并拉起的驱动载荷，保证入表与驱动启动同属不可取消的原子单元。
pub(super) enum PendingDriver {
    Command(Box<CommandDriverSpec>),
    Timer {
        mgr: Arc<BackgroundTaskManager>,
        boot_deadline: Option<u64>,
        cancel_rx: watch::Receiver<bool>,
        stopping: watch::Receiver<bool>,
    },
    #[cfg(test)]
    Noop,
}

impl PendingDriver {
    pub(super) async fn abort_before_start(&mut self) {
        if let Self::Command(spec) = self {
            mesh_execution::terminate(&mut spec.child).await;
            spec.group_guard.disarm();
        }
    }

    fn emit_changed(&self, sid: &str) {
        match self {
            Self::Command(spec) => spec.mgr.emit_changed(sid),
            Self::Timer { mgr, .. } => mgr.emit_changed(sid),
            #[cfg(test)]
            Self::Noop => {}
        }
    }

    fn spawn(self, sid: String, task: Arc<ManagedTask>, wake_gate: Arc<Mutex<()>>) {
        match self {
            Self::Command(mut spec) => {
                spec.group_guard.disarm();
                let mgr = Arc::clone(&spec.mgr);
                mgr.spawn_command_driver(sid, task, wake_gate, *spec);
            }
            Self::Timer {
                mgr,
                boot_deadline,
                cancel_rx,
                stopping,
            } => {
                mgr.spawn_timer_driver(sid, task, boot_deadline, wake_gate, cancel_rx, stopping);
            }
            #[cfg(test)]
            Self::Noop => {}
        }
    }
}

/// 持久化完成后的待入表事务上下文（打包参数以满足 `clippy::too_many_arguments`）。
pub(super) struct PendingInsert<'a> {
    pub(super) store: &'a SnapshotStore,
    pub(super) tasks_map: &'a Mutex<HashMap<String, SessionTasks>>,
    pub(super) sid: String,
    pub(super) task: Arc<ManagedTask>,
    pub(super) new_wake_gate: Arc<Mutex<()>>,
    pub(super) slot: Option<SpawnSlotGuard>,
    pub(super) rollback_snap: Option<SessionSnapshot>,
    pub(super) driver: PendingDriver,
    pub(super) io_guard: tokio::sync::OwnedMutexGuard<()>,
}

type InsertReplyTx = tokio::sync::oneshot::Sender<Result<BgTaskInfo, WorkspaceError>>;

/// 将持久化写入、内存入表、驱动协程拉起与取消回滚绑定在同一原子协程内，全程持有 `io_guard`；
/// 若调用方在返回前取消，立即摘除幽灵任务、释放防休眠租约、终止未交接子进程并回滚快照。
pub(super) async fn finalize_insert_or_rollback(ctx: PendingInsert<'_>, tx: InsertReplyTx) {
    let PendingInsert {
        store,
        tasks_map,
        sid,
        task,
        new_wake_gate,
        slot,
        rollback_snap,
        mut driver,
        io_guard,
    } = ctx;
    let mut guard = tasks_map.lock().await;
    if tx.is_closed() {
        drop(guard);
        drop(slot);
        driver.abort_before_start().await;
        if let Err(err) = store.write_or_remove(sid.clone(), rollback_snap).await {
            tracing::warn!(session_id = %sid, error = %err, "取消回滚清理后台任务快照失败");
        }
        drop(io_guard);
        return;
    }
    task.arm_keep_awake();
    let info = task.snapshot();
    let inserted_id = task.id.clone();
    let bucket = guard
        .entry(sid.clone())
        .or_insert_with(|| SessionTasks::new(new_wake_gate));
    bucket.items.push(Arc::clone(&task));
    let gate = Arc::clone(&bucket.wake_gate);
    if tx.send(Ok(info)).is_err() {
        rollback_inserted_locked(guard, &sid, &inserted_id, task, slot, store, rollback_snap).await;
        driver.abort_before_start().await;
        drop(io_guard);
        return;
    }
    driver.emit_changed(&sid);
    if let Some(s) = slot {
        s.release();
    }
    drop(guard);
    drop(io_guard);
    // 让渡一次调度，确保已唤醒的调用方先于零延迟定时器被轮询，同时仍处于不可取消的原子协程内拉起驱动。
    tokio::task::yield_now().await;
    driver.spawn(sid, task, gate);
}

pub(super) async fn rollback_inserted_locked(
    mut guard: tokio::sync::MutexGuard<'_, HashMap<String, SessionTasks>>,
    sid: &str,
    inserted_id: &str,
    task: Arc<ManagedTask>,
    slot: Option<SpawnSlotGuard>,
    store: &SnapshotStore,
    rollback_snap: Option<SessionSnapshot>,
) {
    // 极端取消窗口：调用方 rx 在 is_closed() 与 send() 之间析构，同步摘除任务、释放 KeepAwake 与槽位并回滚快照。
    task.cancel_running(now_ms());
    if let Some(b) = guard.get_mut(sid) {
        b.items.retain(|t| t.id != inserted_id);
        if b.items.is_empty() {
            guard.remove(sid);
        }
    }
    drop(guard);
    drop(slot);
    if let Err(err) = store.write_or_remove(sid.to_owned(), rollback_snap).await {
        tracing::warn!(session_id = %sid, error = %err, "取消回滚清理后台任务快照失败");
    }
}
