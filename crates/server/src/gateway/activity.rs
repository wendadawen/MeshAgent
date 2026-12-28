//! 本机 Hub 实时活跃负载快照（`runtime/activity.json`）：仅在活跃会话/后台任务数量变更时原子落盘，
//! 供桌面端更新器与空闲切新守卫无需额外鉴权即可零延迟判断本机 Hub 是否正忙。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mesh_protocol::{Event, EventEnvelope};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;

use crate::gateway::discovery::remove_discovery_if_owned;
use crate::sessions::SessionManager;
use crate::workspace::BackgroundTaskManager;

/// 相对于 Hub 数据目录的活跃快照路径。
pub(crate) const ACTIVITY_REL_PATH: &str = "runtime/activity.json";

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

/// 异步原子写入单次活跃负载快照（`0o600` 权限）。
async fn write_activity(
    path: &Path,
    pid: u32,
    active_sessions: usize,
    active_bg_tasks: usize,
) -> Result<(), String> {
    let payload = serde_json::json!({
        "pid": pid,
        "active_sessions": active_sessions,
        "active_bg_tasks": active_bg_tasks,
    });
    let bytes = serde_json::to_vec(&payload).map_err(|err| err.to_string())?;
    let target = path.to_path_buf();
    tokio::task::spawn_blocking(move || crate::fs_util::write_private_atomic_mkdir(&target, &bytes))
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())
}

/// 写入初始活跃快照并拉起事件驱动同步任务；仅在 `(active_sessions, active_bg_tasks)` 变化时落盘。
pub(crate) async fn spawn_activity_tracker(
    path: PathBuf,
    pid: u32,
    sessions: Arc<SessionManager>,
    bg_tasks: Arc<BackgroundTaskManager>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
    mut stop_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let mut session_rx = sessions.subscribe();
    let mut ephemeral_rx = ephemeral_tx.subscribe();
    let initial = (
        sessions.active_session_count().await,
        bg_tasks.active_task_count().await,
    );
    if let Err(err) = write_activity(&path, pid, initial.0, initial.1).await {
        tracing::warn!(error = %err, "写入初始 Hub 活跃快照失败");
    }

    tokio::spawn(async move {
        let mut last = initial;
        loop {
            if *stop_rx.borrow() {
                break;
            }
            let should_refresh = tokio::select! {
                biased;
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                    false
                }
                ev = session_rx.recv() => match ev {
                    Ok(env) => matches!(env.event, Event::SessionUpdated { .. }),
                    Err(broadcast::error::RecvError::Lagged(_)) => true,
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                ev = ephemeral_rx.recv() => match ev {
                    Ok(env) => matches!(env.event, Event::BgTasksChanged),
                    Err(broadcast::error::RecvError::Lagged(_)) => true,
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            };
            if !should_refresh || *stop_rx.borrow() {
                continue;
            }
            let next = (
                sessions.active_session_count().await,
                bg_tasks.active_task_count().await,
            );
            if next == last {
                continue;
            }
            last = next;
            if let Err(err) = write_activity(&path, pid, next.0, next.1).await {
                tracing::debug!(error = %err, "更新 Hub 活跃快照失败");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn activity_file_writes_private_json_and_drops_only_when_owned()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("mesh-activity-{}", uuid::Uuid::new_v4()));
        let path = dir.join(ACTIVITY_REL_PATH);
        write_activity(&path, 4242, 2, 1).await?;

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
}
