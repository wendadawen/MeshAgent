//! 任务终态与唤醒投递分开提交；会话级闸门确保归档返回后不再调用会话层。
use super::clock::now_ms;
use super::task::TaskEnd;
use super::*;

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
            status, exit_code, ..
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
                status,
                exit_code,
                finished_at,
                pending.clone(),
            )
        };
        let (status, note, pending) = match self
            .store
            .write_or_remove(session_id.to_owned(), Some(prospective))
            .await
        {
            Ok(()) => (status, None, pending),
            Err(err) => {
                tracing::warn!(session_id, task_id = %task.id, %err, "后台任务终态落盘失败，标记未送达并跳过唤醒");
                (
                    BgTaskStatus::Failed,
                    Some("[状态落盘失败] 任务已结束，但结果未能持久化且未发送唤醒通知。"),
                    None,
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
                self.deliver_pending(session_id, task, wake_gate).await;
            }
        }
    }

    /// 调用者持有 wake_gate，但投递与重试退避期间均不持有 io_lock 或全局表锁。
    pub(super) async fn deliver_pending(
        self: &Arc<Self>,
        sid: &str,
        task: &Arc<ManagedTask>,
        gate: &Arc<Mutex<()>>,
    ) {
        let mut acknowledged = false;
        if self.try_delivery(sid, task, &mut acknowledged).await {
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
                if mgr.try_delivery(&sid, &task, &mut acknowledged).await {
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
            let Some(message) = task.pending() else {
                return true;
            };
            if !self
                .tasks
                .lock()
                .await
                .get(sid)
                .is_some_and(|b| b.items.iter().any(|t| Arc::ptr_eq(t, task)))
            {
                return true;
            }
            let cb = crate::util::lock_unpoisoned(&self.on_wake).clone();
            let mut stopping = self.stopping.subscribe();
            let result = match cb {
                Some(cb) => tokio::select! {
                    biased;
                    _ = stopping.wait_for(|&stopped| stopped) => return true,
                    result = async { cb(BgWakeNotice { session_id: sid.to_owned(), message }).await } => result,
                },
                None => Err("尚未装配会话唤醒回调".into()),
            };
            if let Err(err) = result {
                tracing::warn!(session_id = sid, task_id = %task.id, %err, "后台任务唤醒未获确认，保留待投递状态并重试");
                return false;
            }
            *acknowledged = true;
        }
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
            for record in &mut tasks {
                if record.id == task.id {
                    record.wake_pending = None;
                }
            }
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
            tracing::warn!(session_id = sid, task_id = %task.id, %err, "唤醒已确认，稍后重试回写快照");
            return false;
        }
        let mut guard = self.tasks.lock().await;
        crate::util::lock_unpoisoned(&task.state).wake_pending = None;
        prune_finished_locked(&mut guard, sid, None);
        tracing::debug!(session_id = sid, task_id = %task.id, "唤醒投递已确认并落盘");
        true
    }
}

/// 独立执行的取消逻辑，避免调用方在 `write_stop_snapshot` 挂起点取消后盘/内存状态分裂（BUG-363）。
pub(super) async fn stop_detached(
    store: SnapshotStore,
    tasks: Arc<Mutex<HashMap<String, SessionTasks>>>,
    io_lock: Arc<Mutex<()>>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
    session_id: String,
    task_id: String,
) -> Result<BgTaskInfo, WorkspaceError> {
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
        if !task.is_running() {
            let info = task.snapshot();
            drop(guard);
            drop(io_guard);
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
            BgTaskStatus::Stopped,
            None,
            now,
            None,
        );
        (task, now, snap)
    };

    // 仅将写盘与落盘成功后的内存提交绑定在独立任务内，兼顾首轮同步拿锁与取消不分裂（BUG-363）。
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _io_guard = io_guard;
        if let Err(err) = store
            .write_stop_snapshot(session_id.clone(), prospective)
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

struct RollbackTarget {
    store: SnapshotStore,
    tasks: Arc<Mutex<HashMap<String, SessionTasks>>>,
    io_lock: Arc<Mutex<()>>,
    session_id: String,
    task_id: String,
}

/// 持久化入表取消回滚守卫：若调用方在 `write_or_remove` 挂起点被取消，后台清理磁盘残留幽灵记录（BUG-364）。
pub(super) struct PersistRollbackGuard {
    target: Option<RollbackTarget>,
}

impl PersistRollbackGuard {
    pub(super) fn new(
        store: SnapshotStore,
        tasks: Arc<Mutex<HashMap<String, SessionTasks>>>,
        io_lock: Arc<Mutex<()>>,
        session_id: String,
        task_id: String,
    ) -> Self {
        Self {
            target: Some(RollbackTarget {
                store,
                tasks,
                io_lock,
                session_id,
                task_id,
            }),
        }
    }

    pub(super) fn disarm(&mut self) {
        self.target = None;
    }
}

impl Drop for PersistRollbackGuard {
    fn drop(&mut self) {
        let Some(RollbackTarget {
            store,
            tasks,
            io_lock,
            session_id,
            task_id,
        }) = self.target.take()
        else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _io = io_lock.lock().await;
                let snap = {
                    let guard = tasks.lock().await;
                    let Some(bucket) = guard.get(&session_id) else {
                        return;
                    };
                    if bucket.items.iter().any(|t| t.id == task_id) {
                        return;
                    }
                    let items: Vec<_> = bucket.items.iter().map(|t| t.to_persisted()).collect();
                    (!items.is_empty()).then(|| SessionSnapshot {
                        version: SNAPSHOT_VERSION,
                        session_id: session_id.clone(),
                        tasks: items,
                    })
                };
                let _ = store.write_or_remove(session_id, snap).await;
            });
        }
    }
}

/// 进程组同步强杀守卫：在 `spawn` 与入表之间若 Future 被取消，确保连同孙进程组一并终止（BUG-942）。
pub(super) struct ProcessGroupDropGuard(Option<u32>);

impl ProcessGroupDropGuard {
    pub(super) fn new(pid: u32) -> Self {
        Self(Some(pid))
    }

    pub(super) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroupDropGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.take() {
            let _ = mesh_execution::kill_group(pid, mesh_execution::ProcessSignal::Kill);
        }
    }
}
