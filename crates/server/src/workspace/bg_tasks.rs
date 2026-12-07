//! 第 5 期会话级后台长任务管理：启动、实时日志流（`seq = 0` 瞬态广播）、查询与优雅终止。

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use chrono::Utc;
use mesh_protocol::{BgTaskInfo, Event, EventEnvelope};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, broadcast};
use uuid::Uuid;

use crate::workspace::traits::WorkspaceError;

const MAX_LOG_BYTES: usize = 128 * 1024;
const MAX_TASKS_PER_SESSION: usize = 16;

struct BgTaskEntry {
    info: BgTaskInfo,
    child: Option<Child>,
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
        let running_count = self
            .list(session_id)
            .await
            .into_iter()
            .filter(|t| t.running)
            .count();
        if running_count >= MAX_TASKS_PER_SESSION {
            return Err(WorkspaceError::Io(format!(
                "单个会话最多同时运行 {MAX_TASKS_PER_SESSION} 个后台任务"
            )));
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
            child: Some(child),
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

        // 后台监控进程退出状态
        let monitor_entry = Arc::clone(&entry);
        let monitor_tx = self.ephemeral_tx.clone();
        let sid = session_id.to_owned();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                let mut guard = monitor_entry.lock().await;
                if !guard.info.running {
                    break;
                }
                let status = match guard.child.as_mut() {
                    Some(c) => match c.try_wait() {
                        Ok(Some(st)) => Some(st),
                        Ok(None) => None,
                        Err(_) => {
                            guard.info.running = false;
                            guard.info.finished_at = Some(Utc::now().timestamp_millis());
                            guard.child = None;
                            let updated = guard.info.clone();
                            drop(guard);
                            let _ = monitor_tx.send(EventEnvelope {
                                seq: 0,
                                ts: Utc::now().timestamp_millis(),
                                session_id: Some(sid),
                                event: Event::BgTaskUpdated { task: updated },
                            });
                            break;
                        }
                    },
                    None => break,
                };
                if let Some(st) = status {
                    guard.info.running = false;
                    guard.info.exit_code = st.code();
                    guard.info.finished_at = Some(Utc::now().timestamp_millis());
                    guard.child = None;
                    let updated = guard.info.clone();
                    drop(guard);
                    let _ = monitor_tx.send(EventEnvelope {
                        seq: 0,
                        ts: Utc::now().timestamp_millis(),
                        session_id: Some(sid),
                        event: Event::BgTaskUpdated { task: updated },
                    });
                    break;
                }
            }
        });

        Ok(info)
    }

    pub async fn stop(&self, task_id: &str) -> Result<BgTaskInfo, WorkspaceError> {
        let entry = self.get(task_id).await?;
        let updated = {
            let mut guard = entry.lock().await;
            if let Some(mut child) = guard.child.take() {
                kill_task_process(&mut child).await;
            }
            if guard.info.running {
                guard.info.running = false;
                guard.info.finished_at = Some(Utc::now().timestamp_millis());
            }
            guard.info.clone()
        };
        self.emit_updated(&updated);
        Ok(updated)
    }

    pub async fn log(&self, task_id: &str) -> Result<(String, bool), WorkspaceError> {
        let entry = self.get(task_id).await?;
        let guard = entry.lock().await;
        Ok((guard.log.clone(), guard.truncated))
    }

    pub async fn stop_for_session(&self, session_id: &str) {
        let list = self.list(session_id).await;
        for task in list {
            if task.running {
                let _ = self.stop(&task.id).await;
            }
        }
    }

    pub async fn shutdown_all(&self) {
        let items: Vec<Arc<Mutex<BgTaskEntry>>> = {
            let mut map = self.entries.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for item in items {
            let mut guard = item.lock().await;
            if let Some(mut child) = guard.child.take() {
                kill_task_process(&mut child).await;
            }
        }
    }

    async fn get(&self, task_id: &str) -> Result<Arc<Mutex<BgTaskEntry>>, WorkspaceError> {
        self.entries
            .lock()
            .await
            .get(task_id)
            .cloned()
            .ok_or_else(|| WorkspaceError::NotFound(task_id.to_owned()))
    }

    fn emit_updated(&self, task: &BgTaskInfo) {
        let _ = self.ephemeral_tx.send(EventEnvelope {
            seq: 0,
            ts: Utc::now().timestamp_millis(),
            session_id: Some(task.session_id.clone()),
            event: Event::BgTaskUpdated { task: task.clone() },
        });
    }
}

fn spawn_log_pump<R>(
    mut reader: R,
    entry: Arc<Mutex<BgTaskEntry>>,
    tx: broadcast::Sender<EventEnvelope>,
    session_id: String,
    task_id: String,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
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
                            let excess = guard.log.len() - MAX_LOG_BYTES;
                            let mut cut = excess;
                            while cut < guard.log.len() && !guard.log.is_char_boundary(cut) {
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
        let _ = Command::new("kill")
            .args(["-TERM", "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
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

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut saw_done = false;
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await {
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
        Ok(())
    }
}
