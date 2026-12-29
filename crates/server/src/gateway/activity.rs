//! 本机 Hub 实时活跃负载快照（`runtime/activity.json`）：仅在活跃会话/后台任务数量变更时原子落盘，
//! 供桌面端更新器与空闲切新守卫无需额外鉴权即可零延迟判断本机 Hub 是否正忙。

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mesh_protocol::{Event, EventEnvelope};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::gateway::discovery::remove_discovery_if_owned;
use crate::sessions::SessionManager;
use crate::workspace::BackgroundTaskManager;

/// 相对于 Hub 数据目录的活跃快照路径。
pub(crate) const ACTIVITY_REL_PATH: &str = "runtime/activity.json";
const MAX_WRITE_RETRIES: u8 = 3;
const INITIAL_RETRY_BACKOFF: Duration = Duration::from_millis(200);

/// 跟踪已确认落盘的活跃计数与失败后的有限退避重试状态。
#[derive(Default)]
struct ActivitySyncState {
    last_written: Option<(usize, usize)>,
    retry_attempts: u8,
    retry_at: Option<Instant>,
}

impl ActivitySyncState {
    async fn sync<F, Fut>(
        &mut self,
        next: (usize, usize),
        from_retry: bool,
        write: F,
    ) -> Result<bool, String>
    where
        F: FnOnce(usize, usize) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        if self.last_written == Some(next) {
            self.retry_attempts = 0;
            self.retry_at = None;
            return Ok(false);
        }
        if !from_retry {
            self.retry_attempts = 0;
        }
        match write(next.0, next.1).await {
            Ok(()) => {
                self.last_written = Some(next);
                self.retry_attempts = 0;
                self.retry_at = None;
                Ok(true)
            }
            Err(err) => {
                if self.retry_attempts < MAX_WRITE_RETRIES {
                    let shift = u32::from(self.retry_attempts);
                    let delay = INITIAL_RETRY_BACKOFF.saturating_mul(1u32 << shift);
                    self.retry_attempts = self.retry_attempts.saturating_add(1);
                    self.retry_at = Some(Instant::now() + delay);
                } else {
                    // 有限重试耗尽后停止空转，但保留脏状态以便下次事件到来时补写。
                    self.retry_at = None;
                }
                Err(err)
            }
        }
    }
}

/// 停机时按 PID 归属清理 `runtime/activity.json` 的 RAII 守卫。
pub(crate) struct ActivityFile {
    pub(crate) path: PathBuf,
    pub(crate) pid: u32,
    pub(crate) done: Arc<AtomicBool>,
}

impl Drop for ActivityFile {
    fn drop(&mut self) {
        if !self.done.swap(true, Ordering::SeqCst) {
            remove_discovery_if_owned(&self.path, self.pid);
        }
    }
}

/// 原子写入单次活跃负载快照（`0o600` 权限）：先获取 `detached_tasks` permit 再查取消标志，
/// 并在 `spawn_blocking` 写盘/rename 前二次复核取消，彻底消除 2s 短路竞态逃逸。
async fn write_activity(
    target: &ActivityTarget,
    stop_rx: &watch::Receiver<bool>,
    active_sessions: usize,
    active_bg_tasks: usize,
) -> Result<(), String> {
    let permit = target.detached.as_ref().map(super::DetachedTasks::track);
    if *stop_rx.borrow()
        || target
            .cancel_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    {
        return Err("Hub 正在停机，已跳过活跃快照写入".into());
    }
    let payload = serde_json::json!({
        "pid": target.pid,
        "active_sessions": active_sessions,
        "active_bg_tasks": active_bg_tasks,
    });
    let bytes = serde_json::to_vec(&payload).map_err(|err| err.to_string())?;
    let path = target.path.clone();
    let stop_check = stop_rx.clone();
    let cancel_check = target.cancel_flag.as_ref().map(Arc::clone);
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let is_cancelled = || {
            *stop_check.borrow()
                || cancel_check
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Acquire))
        };
        crate::fs_util::write_private_atomic_mkdir_cancellable(&path, &bytes, &is_cancelled)
    })
    .await
    .map_err(|err| err.to_string())?
    .map_err(|err| err.to_string())
}

async fn wait_retry(retry_at: Option<Instant>) {
    match retry_at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

pub(super) struct ActivityTarget {
    pub(super) path: PathBuf,
    pub(super) pid: u32,
    pub(super) detached: Option<Arc<super::DetachedTasks>>,
    pub(super) cancel_flag: Option<Arc<AtomicBool>>,
}

/// 写入初始活跃快照并拉起事件驱动同步任务；仅在落盘成功后推进已写状态，失败时保留脏状态并有限重试。
pub(crate) async fn spawn_activity_tracker(
    target: ActivityTarget,
    sessions: Arc<SessionManager>,
    bg_tasks: Arc<BackgroundTaskManager>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
    stop_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    spawn_activity_tracker_inner(target, sessions, bg_tasks, ephemeral_tx, stop_rx, None).await
}

async fn spawn_activity_tracker_inner(
    target: ActivityTarget,
    sessions: Arc<SessionManager>,
    bg_tasks: Arc<BackgroundTaskManager>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
    mut stop_rx: watch::Receiver<bool>,
    on_attempt: Option<Arc<tokio::sync::Notify>>,
) -> JoinHandle<()> {
    let mut session_rx = sessions.subscribe();
    let mut ephemeral_rx = ephemeral_tx.subscribe();
    let mut sync_state = ActivitySyncState::default();
    let initial = (
        sessions.active_session_count().await,
        bg_tasks.active_task_count().await,
    );
    if !*stop_rx.borrow()
        && let Err(err) = sync_state
            .sync(initial, false, |s, b| {
                write_activity(&target, &stop_rx, s, b)
            })
            .await
    {
        tracing::warn!(error = %err, "写入初始 Hub 活跃快照失败，已保留待补写状态");
    }

    tokio::spawn(async move {
        loop {
            if *stop_rx.borrow() {
                break;
            }
            let retry_at = sync_state.retry_at;
            let trigger = tokio::select! {
                biased;
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                    None
                }
                ev = session_rx.recv() => match ev {
                    Ok(env) if matches!(env.event, Event::SessionUpdated { .. }) => Some(false),
                    Ok(_) => None,
                    Err(broadcast::error::RecvError::Lagged(_)) => Some(false),
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                ev = ephemeral_rx.recv() => match ev {
                    Ok(env) if matches!(env.event, Event::BgTasksChanged) => Some(false),
                    Ok(_) => None,
                    Err(broadcast::error::RecvError::Lagged(_)) => Some(false),
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = wait_retry(retry_at), if retry_at.is_some() => Some(true),
            };
            let Some(from_retry) = trigger else {
                continue;
            };
            if *stop_rx.borrow() {
                break;
            }
            let next = (
                sessions.active_session_count().await,
                bg_tasks.active_task_count().await,
            );
            if *stop_rx.borrow() {
                break;
            }
            if let Err(err) = sync_state
                .sync(next, from_retry, |s, b| {
                    write_activity(&target, &stop_rx, s, b)
                })
                .await
            {
                tracing::debug!(error = %err, from_retry, "更新 Hub 活跃快照失败，保留待补写状态");
            }
            if let Some(notify) = &on_attempt {
                notify.notify_waiters();
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn activity_file_writes_private_json_and_drops_only_when_owned()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("mesh-activity-{}", uuid::Uuid::new_v4()));
        let path = dir.join(ACTIVITY_REL_PATH);
        let (_stop_tx, stop_rx) = watch::channel(false);
        let target = ActivityTarget {
            path: path.clone(),
            pid: 4242,
            detached: None,
            cancel_flag: None,
        };
        write_activity(&target, &stop_rx, 2, 1).await?;

        let val: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
        assert_eq!(val["pid"], 4242);
        assert_eq!(val["active_sessions"], 2);
        assert_eq!(val["active_bg_tasks"], 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&path)?.permissions().mode() & 0o777,
                0o600
            );
        }

        // 其他 PID 的守卫释放时不得误删本文件。
        drop(ActivityFile {
            path: path.clone(),
            pid: 9999,
            done: Arc::new(AtomicBool::new(false)),
        });
        assert!(path.exists());

        // 同 PID 守卫释放时立即清理。
        drop(ActivityFile {
            path: path.clone(),
            pid: 4242,
            done: Arc::new(AtomicBool::new(false)),
        });
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn failed_write_keeps_dirty_state_retries_bounded_and_recovers_on_next_event() {
        let mut state = ActivitySyncState::default();
        let writes = AtomicUsize::new(0);

        // 首次写入失败时 last_written 仍为空，并安排有限退避重试。
        assert!(
            state
                .sync((1, 0), false, |_, _| {
                    writes.fetch_add(1, Ordering::SeqCst);
                    async { Err("disk full".into()) }
                })
                .await
                .is_err()
        );
        assert_eq!(state.last_written, None);
        assert_eq!(state.retry_attempts, 1);
        assert!(state.retry_at.is_some());

        // 连续有限重试失败达到上限后停止空转重试，但保持脏状态。
        for expected in [2u8, 3u8] {
            assert!(
                state
                    .sync((1, 0), true, |_, _| {
                        writes.fetch_add(1, Ordering::SeqCst);
                        async { Err("disk full".into()) }
                    })
                    .await
                    .is_err()
            );
            assert_eq!(state.last_written, None);
            assert_eq!(state.retry_attempts, expected);
            assert!(state.retry_at.is_some());
        }
        assert!(
            state
                .sync((1, 0), true, |_, _| {
                    writes.fetch_add(1, Ordering::SeqCst);
                    async { Err("disk full".into()) }
                })
                .await
                .is_err()
        );
        assert_eq!(state.last_written, None);
        assert!(state.retry_at.is_none());

        // 下一次事件即便计数仍是 (1, 0)，也必须补写并推进 last_written。
        let wrote = state
            .sync((1, 0), false, |s, b| {
                writes.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!((s, b), (1, 0));
                    Ok(())
                }
            })
            .await
            .unwrap();
        assert!(wrote);
        assert_eq!(state.last_written, Some((1, 0)));
        assert_eq!(state.retry_attempts, 0);
        assert!(state.retry_at.is_none());

        // 再次写盘失败时不得把旧成功态 Some((1, 0)) 覆盖成新失败态 (2, 1)。
        assert!(
            state
                .sync((2, 1), false, |_, _| {
                    writes.fetch_add(1, Ordering::SeqCst);
                    async { Err("temp io".into()) }
                })
                .await
                .is_err()
        );
        assert_eq!(state.last_written, Some((1, 0)));
        assert!(state.retry_at.is_some());

        let recovered = state
            .sync((2, 1), true, |s, b| {
                writes.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!((s, b), (2, 1));
                    Ok(())
                }
            })
            .await
            .unwrap();
        assert!(recovered);
        assert_eq!(state.last_written, Some((2, 1)));
        assert_eq!(writes.load(Ordering::SeqCst), 7);
    }

    #[tokio::test]
    async fn tracker_recovers_after_initial_write_failure_on_bg_task_event()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, app) = crate::gateway::tests::test_app_state().await?;
        let base = std::env::temp_dir().join(format!("mesh-act-rec-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base)?;
        // 先用普通文件占住 runtime 路径，迫使初始 write_activity 失败。
        let runtime_blocker = base.join("runtime");
        std::fs::write(&runtime_blocker, b"blocker")?;
        let path = base.join(ACTIVITY_REL_PATH);
        let (stop_tx, stop_rx) = watch::channel(false);
        let attempted = Arc::new(tokio::sync::Notify::new());
        let handle = spawn_activity_tracker_inner(
            ActivityTarget {
                path: path.clone(),
                pid: 5151,
                detached: None,
                cancel_flag: None,
            },
            Arc::clone(&app.sessions),
            Arc::clone(&app.bg_tasks),
            app.ephemeral_tx.clone(),
            stop_rx,
            Some(Arc::clone(&attempted)),
        )
        .await;
        assert!(!path.exists());

        // 解除阻塞并发送 BgTasksChanged，即使计数仍为 (0, 0) 也应补写出初始快照。
        std::fs::remove_file(&runtime_blocker)?;
        let notified = attempted.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let _ = app.ephemeral_tx.send(EventEnvelope {
            seq: 0,
            ts: 1,
            session_id: None,
            event: Event::BgTasksChanged,
        });
        tokio::time::timeout(Duration::from_secs(3), notified).await?;
        let val: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
        assert_eq!(val["pid"], 5151);
        assert_eq!(val["active_sessions"], 0);
        assert_eq!(val["active_bg_tasks"], 0);

        let _ = stop_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle).await??;
        let _ = std::fs::remove_dir_all(&base);
        Ok(())
    }
}
