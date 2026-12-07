//! 第 5 期会话级后台长任务管理：启动、实时日志流（`seq = 0` 瞬态广播）、事件驱动退出监控与进程组强杀回收。

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use mesh_protocol::{BgTaskInfo, Event, EventEnvelope};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, broadcast, oneshot};
use uuid::Uuid;

use crate::workspace::traits::WorkspaceError;

const MAX_LOG_BYTES: usize = 128 * 1024;
const MAX_RUNNING_PER_SESSION: usize = 8;
const MAX_RUNNING_GLOBAL: usize = 32;
const MAX_RETAINED_PER_SESSION: usize = 24;

struct BgTaskEntry {
    info: BgTaskInfo,
    stop_tx: Option<oneshot::Sender<()>>,
    log: String,
    truncated: bool,
}

/// 会话隔离后台长任务管理器。
#[derive(Clone)]
pub struct BgTaskManager {
    entries: Arc<Mutex<HashMap<String, Arc<Mutex<BgTaskEntry>>>>>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
}

impl BgTaskManager {
    pub fn new(ephemeral_tx: broadcast::Sender<EventEnvelope>) -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            ephemeral_tx,
        }
    }

    pub async fn list(&self, session_id: &str) -> Vec<BgTaskInfo> {
        let items: Vec<Arc<Mutex<BgTaskEntry>>> = {
            let map = self.entries.lock().await;
            map.values().cloned().collect()
        };
        let mut out = Vec::new();
        for item in items {
            let guard = item.lock().await;
            if guard.info.session_id == session_id {
                out.push(guard.info.clone());
            }
        }
        out.sort_by_key(|a| std::cmp::Reverse(a.started_at));
        out
    }

    pub async fn start(
        &self,
        session_id: &str,
        cwd: &Path,
        command: &str,
    ) -> Result<BgTaskInfo, WorkspaceError> {
        let trimmed = command.trim();
        if trimmed.is_empty() {
            return Err(WorkspaceError::InvalidPath("后台任务命令不能为空".into()));
        }

        // 持锁校验单会话与全局并发上限并裁剪已结束历史条目，避免 TOCTOU 与内存无限增长。
        {
            let mut map = self.entries.lock().await;
            let mut total_running = 0usize;
            let mut sess_running = 0usize;
            let mut sess_finished: Vec<(String, i64)> = Vec::new();
            for (id, item) in map.iter() {
                let g = item.lock().await;
                if g.info.running {
                    total_running += 1;
                    if g.info.session_id == session_id {
                        sess_running += 1;
                    }
                } else if g.info.session_id == session_id {
                    sess_finished.push((id.clone(), g.info.started_at));
                }
            }
            if sess_running >= MAX_RUNNING_PER_SESSION {
                return Err(WorkspaceError::Io(format!(
                    "单个会话最多同时运行 {MAX_RUNNING_PER_SESSION} 个后台任务"
                )));
            }
            if total_running >= MAX_RUNNING_GLOBAL {
                return Err(WorkspaceError::Io(format!(
                    "Hub 最多同时运行 {MAX_RUNNING_GLOBAL} 个后台任务"
                )));
            }
            if sess_finished.len() >= MAX_RETAINED_PER_SESSION {
                sess_finished.sort_by_key(|(_, ts)| *ts);
                let drop_n = sess_finished.len() + 1 - MAX_RETAINED_PER_SESSION;
                for (old_id, _) in sess_finished.into_iter().take(drop_n) {
                    map.remove(&old_id);
                }
            }
        }

        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd");
            c.args(["/C", trimmed]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = Command::new("/bin/sh");
            c.args(["-lc", trimmed]);
            c.process_group(0);
            c
        };

        cmd.current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|err| WorkspaceError::Io(format!("启动后台任务失败: {err}")))?;
        let pid = child.id();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let (stop_tx, stop_rx) = oneshot::channel();
        let task_id = format!("bg-{}", Uuid::new_v4().simple());
        let info = BgTaskInfo {
            id: task_id.clone(),
            session_id: session_id.to_owned(),
            command: trimmed.to_owned(),
            pid,
            running: true,
            exit_code: None,
            started_at: Utc::now().timestamp_millis(),
            finished_at: None,
        };
        let entry = Arc::new(Mutex::new(BgTaskEntry {
            info: info.clone(),
            stop_tx: Some(stop_tx),
            log: String::new(),
            truncated: false,
        }));

        self.entries
            .lock()
            .await
            .insert(task_id.clone(), Arc::clone(&entry));
        self.emit_updated(&info);

        if let Some(out) = stdout {
            spawn_log_pump(
                out,
                Arc::clone(&entry),
                self.ephemeral_tx.clone(),
                session_id.to_owned(),
                task_id.clone(),
            );
        }
        if let Some(err) = stderr {
            spawn_log_pump(
                err,
                Arc::clone(&entry),
                self.ephemeral_tx.clone(),
                session_id.to_owned(),
                task_id.clone(),
            );
        }

        // 事件驱动等待退出或停止信号，零固定 sleep 轮询。
        let monitor_entry = Arc::clone(&entry);
        let monitor_tx = self.ephemeral_tx.clone();
        let sid = session_id.to_owned();
        tokio::spawn(async move {
            let exit_code = wait_or_kill(child, stop_rx).await;
            let updated = {
                let mut guard = monitor_entry.lock().await;
                if !guard.info.running {
                    return;
                }
                guard.info.running = false;
                guard.info.exit_code = exit_code;
                guard.info.finished_at = Some(Utc::now().timestamp_millis());
                guard.stop_tx = None;
                guard.info.clone()
            };
            let _ = monitor_tx.send(EventEnvelope {
                seq: 0,
                ts: Utc::now().timestamp_millis(),
                session_id: Some(sid),
                event: Event::BgTaskUpdated { task: updated },
            });
        });

        Ok(info)
    }

    pub async fn stop(&self, task_id: &str) -> Result<BgTaskInfo, WorkspaceError> {
        let entry = self.get(task_id).await?;
        let info = {
            let mut guard = entry.lock().await;
            if let Some(tx) = guard.stop_tx.take() {
                let _ = tx.send(());
            }
            guard.info.running = false;
            guard.info.finished_at = Some(Utc::now().timestamp_millis());
            guard.info.clone()
        };
        self.emit_updated(&info);
        Ok(info)
    }

    pub async fn log(&self, task_id: &str) -> Result<(String, bool), WorkspaceError> {
        let entry = self.get(task_id).await?;
        let guard = entry.lock().await;
        Ok((guard.log.clone(), guard.truncated))
    }

    /// 停止并彻底清理归档会话的全部后台任务条目，防止长期驻留引发内存泄漏。
    pub async fn stop_for_session(&self, session_id: &str) {
        let removed: Vec<Arc<Mutex<BgTaskEntry>>> = {
            let mut map = self.entries.lock().await;
            let mut ids = Vec::new();
            for (id, item) in map.iter() {
                if item.lock().await.info.session_id == session_id {
                    ids.push(id.clone());
                }
            }
            ids.into_iter().filter_map(|id| map.remove(&id)).collect()
        };
        for item in removed {
            let mut guard = item.lock().await;
            if let Some(tx) = guard.stop_tx.take() {
                let _ = tx.send(());
            }
            guard.info.running = false;
            guard.info.finished_at = Some(Utc::now().timestamp_millis());
        }
    }

    pub async fn shutdown_all(&self) {
        let all: Vec<Arc<Mutex<BgTaskEntry>>> = {
            let mut map = self.entries.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for item in all {
            let mut guard = item.lock().await;
            if let Some(tx) = guard.stop_tx.take() {
                let _ = tx.send(());
            }
            guard.info.running = false;
        }
    }

    async fn get(&self, task_id: &str) -> Result<Arc<Mutex<BgTaskEntry>>, WorkspaceError> {
        self.entries
            .lock()
            .await
            .get(task_id)
            .cloned()
            .ok_or_else(|| WorkspaceError::InvalidPath(format!("后台任务不存在: {task_id}")))
    }

    fn emit_updated(&self, info: &BgTaskInfo) {
        let _ = self.ephemeral_tx.send(EventEnvelope {
            seq: 0,
            ts: Utc::now().timestamp_millis(),
            session_id: Some(info.session_id.clone()),
            event: Event::BgTaskUpdated { task: info.clone() },
        });
    }
}

async fn wait_or_kill(mut child: Child, mut stop_rx: oneshot::Receiver<()>) -> Option<i32> {
    tokio::select! {
        status = child.wait() => status.ok().and_then(|s| s.code()),
        _ = &mut stop_rx => {
            kill_task_process(&mut child).await;
            None
        }
    }
}

fn spawn_log_pump<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    entry: Arc<Mutex<BgTaskEntry>>,
    tx: broadcast::Sender<EventEnvelope>,
    session_id: String,
    task_id: String,
) {
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                    {
                        let mut guard = entry.lock().await;
                        guard.log.push_str(&chunk);
                        if guard.log.len() > MAX_LOG_BYTES {
                            let mut cut = guard.log.len() - MAX_LOG_BYTES;
                            while !guard.log.is_char_boundary(cut) {
                                cut += 1;
                            }
                            guard.log.drain(..cut);
                            guard.truncated = true;
                        }
                    }
                    let _ = tx.send(EventEnvelope {
                        seq: 0,
                        ts: Utc::now().timestamp_millis(),
                        session_id: Some(session_id.clone()),
                        event: Event::BgTaskOutput {
                            task_id: task_id.clone(),
                            chunk,
                        },
                    });
                }
            }
        }
    });
}

async fn kill_task_process(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let pgid = format!("-{pid}");
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            Command::new("kill")
                .args(["-TERM", "--", &pgid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        )
        .await;
        if tokio::time::timeout(Duration::from_millis(200), child.wait())
            .await
            .is_ok()
        {
            return;
        }
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            Command::new("kill")
                .args(["-KILL", "--", &pgid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        )
        .await;
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn starts_streams_and_stops_background_task() -> Result<(), WorkspaceError> {
        let (tx, mut rx) = broadcast::channel(64);
        let mgr = BgTaskManager::new(tx);
        let cwd = std::env::temp_dir();
        let info = mgr.start("s-bg", &cwd, "echo mesh-bg-ok").await?;
        assert_eq!(info.session_id, "s-bg");
        assert_eq!(info.command, "echo mesh-bg-ok");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut saw_done = false;
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
                Ok(Ok(env)) => {
                    if let Event::BgTaskUpdated { task } = env.event
                        && task.id == info.id
                        && !task.running
                    {
                        saw_done = true;
                        break;
                    }
                }
                _ => break,
            }
        }
        assert!(saw_done, "后台任务应在超时内结束并广播 BgTaskUpdated");
        let (log, _) = mgr.log(&info.id).await?;
        assert!(log.contains("mesh-bg-ok"), "日志应包含命令输出: {log}");
        assert_eq!(mgr.list("s-bg").await.len(), 1);
        mgr.stop_for_session("s-bg").await;
        assert!(mgr.list("s-bg").await.is_empty());
        Ok(())
    }
}
