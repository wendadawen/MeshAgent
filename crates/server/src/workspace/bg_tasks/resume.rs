//! 自动继续定时器：复用一次性定时器的落盘、重启恢复与投递重试。

use super::*;

impl BackgroundTaskManager {
    /// 登记一次自动继续，返回到点时间（Unix 毫秒）。
    pub(crate) async fn schedule_resume(
        self: &Arc<Self>,
        session_id: &str,
        delay: Duration,
        ticket: ResumeTicket,
    ) -> Result<i64, WorkspaceError> {
        let info = self
            .schedule_timer_task(
                session_id,
                Some("自动继续".into()),
                delay,
                "自动继续",
                Some(ticket),
            )
            .await?;
        info.fire_at
            .ok_or_else(|| WorkspaceError::Io("自动继续定时器缺少到点时间".into()))
    }

    /// 撤销或结清指定轮次的自动继续。不取唤醒闸门：调用方持有会话锁，而投递中的唤醒正在等它。
    pub(crate) async fn remove_resume(&self, session_id: &str, turn_id: &str) {
        let io_lock = self.io_locks.get_or_create(session_id);
        let _io = io_lock.lock().await;
        let snapshot = {
            let mut guard = self.tasks.lock().await;
            let Some(bucket) = guard.get_mut(session_id) else {
                return;
            };
            bucket.items.retain(|task| {
                let matched = lock_unpoisoned(&task.state)
                    .resume
                    .as_ref()
                    .is_some_and(|t| t.turn_id == turn_id);
                if matched {
                    task.cancel_running(clock::now_ms());
                }
                !matched
            });
            bucket_snapshot(session_id, bucket)
        };
        self.write_resume_snapshot(session_id, snapshot).await;
    }

    /// 落盘里尚未执行的自动继续。须在启动复位忙碌会话之前读取。
    pub(crate) async fn stored_resumes(&self) -> Vec<(String, ResumeTicket)> {
        let mut out = Vec::new();
        for (session_id, path) in self.store.list_session_files().await {
            let Some(snapshot) = self.store.load_session(session_id.clone(), path).await else {
                continue;
            };
            let ticket = snapshot
                .tasks
                .into_iter()
                .rev()
                .filter(|t| t.status == BgTaskStatus::Running || t.wake_pending.is_some())
                .find_map(|t| t.resume);
            if let Some(ticket) = ticket {
                out.push((session_id, ticket));
            }
        }
        out
    }

    async fn write_resume_snapshot(&self, session_id: &str, snapshot: Option<SessionSnapshot>) {
        if let Err(err) = self
            .store
            .write_or_remove(session_id.to_owned(), snapshot)
            .await
        {
            tracing::warn!(session_id, %err, "回写自动继续快照失败");
        }
    }
}

fn bucket_snapshot(session_id: &str, bucket: &SessionTasks) -> Option<SessionSnapshot> {
    let mut tasks: Vec<PersistedTask> = bucket.items.iter().map(|t| t.to_persisted()).collect();
    compact_timer_wakes_if_oversized(&mut tasks);
    (!tasks.is_empty()).then(|| SessionSnapshot {
        version: SNAPSHOT_VERSION,
        session_id: session_id.to_owned(),
        tasks,
    })
}
