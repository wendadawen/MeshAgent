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
        let _wake = if end.wake {
            Some(wake_gate.lock().await)
        } else {
            None
        };
        let io_lock = self.io_locks.get_or_create(session_id);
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
        if needs_delivery {
            self.deliver_pending(session_id, task, wake_gate).await;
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
