//! 第 5 期会话隔离远程 PTY 终端：基于 `portable-pty`（零手写 unsafe），常驻 Hub 支持多端同看同敲。

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::Utc;
use mesh_protocol::{Event, EventEnvelope, TerminalInfo};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::workspace::traits::WorkspaceError;

const MAX_SCROLLBACK_BYTES: usize = 128 * 1024;
const MAX_TERMINALS_PER_SESSION: usize = 8;
const MAX_TERMINALS_GLOBAL: usize = 32;
const MAX_WRITE_BYTES: usize = 64 * 1024;

struct PtyEntry {
    info: TerminalInfo,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    scrollback: VecDeque<u8>,
}

/// Hub 级 PTY 终端管理器（按 `session_id` 隔离，输出直接经瞬态通道 `seq = 0` 推送给在线客户端）。
#[derive(Clone)]
pub struct TerminalManager {
    entries: Arc<StdMutex<HashMap<String, Arc<StdMutex<PtyEntry>>>>>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
}

impl TerminalManager {
    pub fn new(ephemeral_tx: broadcast::Sender<EventEnvelope>) -> Self {
        Self {
            entries: Arc::new(StdMutex::new(HashMap::new())),
            ephemeral_tx,
        }
    }

    /// 列出指定会话下的全部终端（先释放外层注册表锁再读各终端元信息，避免嵌套锁死锁）。
    pub fn list(&self, session_id: &str) -> Vec<TerminalInfo> {
        let items: Vec<Arc<StdMutex<PtyEntry>>> = {
            let Ok(map) = self.entries.lock() else {
                return Vec::new();
            };
            map.values().cloned().collect()
        };
        let mut out: Vec<TerminalInfo> = items
            .into_iter()
            .filter_map(|entry| {
                let guard = entry.lock().ok()?;
                (guard.info.session_id == session_id).then(|| guard.info.clone())
            })
            .collect();
        out.sort_by_key(|t| t.created_at);
        out
    }

    /// 返回指定会话下所有仍在运行中的终端根壳进程 PID（供进程树观测器收集终端派生子进程）。
    pub fn pids_for_session(&self, session_id: &str) -> Vec<u32> {
        let items: Vec<Arc<StdMutex<PtyEntry>>> = {
            let Ok(map) = self.entries.lock() else {
                return Vec::new();
            };
            map.values().cloned().collect()
        };
        items
            .into_iter()
            .filter_map(|entry| {
                let guard = entry.lock().ok()?;
                if guard.info.session_id == session_id && !guard.info.exited {
                    guard.child.process_id()
                } else {
                    None
                }
            })
            .collect()
    }

    /// 在指定会话工作目录下创建一个新的交互式 PTY 终端。
    pub fn create(
        &self,
        session_id: &str,
        cwd: &Path,
        cols: u16,
        rows: u16,
    ) -> Result<TerminalInfo, WorkspaceError> {
        let cols = cols.clamp(20, 320);
        let rows = rows.clamp(6, 120);
        let existing_count = self.list(session_id).len();
        if existing_count >= MAX_TERMINALS_PER_SESSION {
            return Err(WorkspaceError::Io(format!(
                "单个会话最多同时打开 {MAX_TERMINALS_PER_SESSION} 个终端"
            )));
        }

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| WorkspaceError::Io(format!("创建 PTY 失败: {err}")))?;

        let mut cmd = build_shell_command(cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|err| WorkspaceError::Io(format!("启动终端 shell 失败: {err}")))?;
        drop(pair.slave);

        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|err| WorkspaceError::Io(format!("克隆 PTY 读取端失败: {err}")))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|err| WorkspaceError::Io(format!("获取 PTY 写入端失败: {err}")))?;

        let terminal_id = format!("term-{}", Uuid::new_v4().simple());
        let info = TerminalInfo {
            id: terminal_id.clone(),
            session_id: session_id.to_owned(),
            title: format!("终端 {}", existing_count + 1),
            cols,
            rows,
            exited: false,
            exit_code: None,
            created_at: Utc::now().timestamp_millis(),
        };
        let entry = Arc::new(StdMutex::new(PtyEntry {
            info: info.clone(),
            master: pair.master,
            writer,
            child,
            scrollback: VecDeque::with_capacity(8192),
        }));

        {
            let mut map = self
                .entries
                .lock()
                .map_err(|_| WorkspaceError::Io("终端注册表锁已损坏".into()))?;
            if map.len() >= MAX_TERMINALS_GLOBAL {
                if let Ok(mut g) = entry.lock() {
                    let _ = g.child.kill();
                }
                return Err(WorkspaceError::Io(format!(
                    "Hub 最多同时打开 {MAX_TERMINALS_GLOBAL} 个终端"
                )));
            }
            let per_sess = map
                .values()
                .filter(|e| {
                    e.lock()
                        .ok()
                        .is_some_and(|g| g.info.session_id == session_id)
                })
                .count();
            if per_sess >= MAX_TERMINALS_PER_SESSION {
                if let Ok(mut g) = entry.lock() {
                    let _ = g.child.kill();
                }
                return Err(WorkspaceError::Io(format!(
                    "单个会话最多同时打开 {MAX_TERMINALS_PER_SESSION} 个终端"
                )));
            }
            map.insert(terminal_id.clone(), Arc::clone(&entry));
        }

        let tx = self.ephemeral_tx.clone();
        let sid = session_id.to_owned();
        let tid = terminal_id.clone();
        if let Err(err) = std::thread::Builder::new()
            .name(format!("mesh-pty-{}", &tid[..tid.len().min(12)]))
            .spawn(move || pump_pty_reader(reader, entry, tx, sid, tid))
        {
            if let Ok(mut map) = self.entries.lock()
                && let Some(removed) = map.remove(&terminal_id)
                && let Ok(mut g) = removed.lock()
            {
                let _ = g.child.kill();
            }
            return Err(WorkspaceError::Io(format!("启动 PTY 读取线程失败: {err}")));
        }

        Ok(info)
    }

    /// 向指定 PTY 写入 Base64 编码的原始输入字节。
    pub fn write(&self, terminal_id: &str, data_base64: &str) -> Result<(), WorkspaceError> {
        let bytes = BASE64
            .decode(data_base64)
            .map_err(|err| WorkspaceError::InvalidPath(format!("终端输入 Base64 无效: {err}")))?;
        if bytes.len() > MAX_WRITE_BYTES {
            return Err(WorkspaceError::InvalidPath(
                "单次终端写入超过 64 KB 上限".into(),
            ));
        }
        let entry = self.get(terminal_id)?;
        let mut guard = entry
            .lock()
            .map_err(|_| WorkspaceError::Io("终端状态锁已损坏".into()))?;
        if guard.info.exited {
            return Ok(());
        }
        guard
            .writer
            .write_all(&bytes)
            .and_then(|_| guard.writer.flush())
            .map_err(|err| WorkspaceError::Io(format!("写入 PTY 失败: {err}")))?;
        Ok(())
    }

    /// 调整指定 PTY 视口尺寸。
    pub fn resize(&self, terminal_id: &str, cols: u16, rows: u16) -> Result<(), WorkspaceError> {
        let cols = cols.clamp(20, 320);
        let rows = rows.clamp(6, 120);
        let entry = self.get(terminal_id)?;
        let mut guard = entry
            .lock()
            .map_err(|_| WorkspaceError::Io("终端状态锁已损坏".into()))?;
        guard
            .master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| WorkspaceError::Io(format!("调整 PTY 尺寸失败: {err}")))?;
        guard.info.cols = cols;
        guard.info.rows = rows;
        Ok(())
    }

    /// 读取指定 PTY 当前回滚缓冲区快照，供前端切换标签或断线重连后立即恢复画面。
    pub fn snapshot(
        &self,
        terminal_id: &str,
    ) -> Result<(String, bool, Option<i32>), WorkspaceError> {
        let entry = self.get(terminal_id)?;
        let guard = entry
            .lock()
            .map_err(|_| WorkspaceError::Io("终端状态锁已损坏".into()))?;
        let bytes: Vec<u8> = guard.scrollback.iter().copied().collect();
        Ok((
            BASE64.encode(&bytes),
            guard.info.exited,
            guard.info.exit_code,
        ))
    }

    /// 关闭并清理指定 PTY 终端。
    pub fn close(&self, terminal_id: &str) -> Result<(), WorkspaceError> {
        let removed = {
            let mut map = self
                .entries
                .lock()
                .map_err(|_| WorkspaceError::Io("终端注册表锁已损坏".into()))?;
            map.remove(terminal_id)
        };
        if let Some(entry) = removed
            && let Ok(mut guard) = entry.lock()
        {
            kill_pty_child(&mut guard.child);
        }
        Ok(())
    }

    /// 关闭某个会话关联的全部终端（会话归档时联动回收）。
    pub fn close_for_session(&self, session_id: &str) {
        let ids: Vec<String> = self.list(session_id).into_iter().map(|t| t.id).collect();
        for id in ids {
            let _ = self.close(&id);
        }
    }

    /// Hub 停机时回收全部 PTY 进程。
    pub fn shutdown_all(&self) {
        let all: Vec<Arc<StdMutex<PtyEntry>>> = {
            let Ok(mut map) = self.entries.lock() else {
                return;
            };
            map.drain().map(|(_, v)| v).collect()
        };
        for entry in all {
            if let Ok(mut guard) = entry.lock() {
                kill_pty_child(&mut guard.child);
            }
        }
    }

    fn get(&self, terminal_id: &str) -> Result<Arc<StdMutex<PtyEntry>>, WorkspaceError> {
        let map = self
            .entries
            .lock()
            .map_err(|_| WorkspaceError::Io("终端注册表锁已损坏".into()))?;
        map.get(terminal_id)
            .cloned()
            .ok_or_else(|| WorkspaceError::NotFound(terminal_id.to_owned()))
    }
}

fn build_shell_command(cwd: &Path) -> CommandBuilder {
    #[cfg(windows)]
    let mut cmd = {
        let shell = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".into());
        CommandBuilder::new(shell)
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty() && Path::new(s).exists())
            .unwrap_or_else(|| "/bin/sh".into());
        let mut c = CommandBuilder::new(shell);
        c.arg("-l");
        c
    };
    cmd.cwd(cwd);
    cmd
}

fn pump_pty_reader(
    mut reader: Box<dyn Read + Send>,
    entry: Arc<StdMutex<PtyEntry>>,
    tx: broadcast::Sender<EventEnvelope>,
    session_id: String,
    terminal_id: String,
) {
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let chunk = &buf[..n];
                if let Ok(mut guard) = entry.lock() {
                    guard.scrollback.extend(chunk.iter().copied());
                    while guard.scrollback.len() > MAX_SCROLLBACK_BYTES {
                        guard.scrollback.pop_front();
                    }
                }
                let _ = tx.send(EventEnvelope {
                    seq: 0,
                    ts: Utc::now().timestamp_millis(),
                    session_id: Some(session_id.clone()),
                    event: Event::TerminalOutput {
                        terminal_id: terminal_id.clone(),
                        data_base64: BASE64.encode(chunk),
                    },
                });
            }
            Err(_) => break,
        }
    }

    let exit_code = entry.lock().ok().and_then(|mut guard| {
        let code = guard
            .child
            .wait()
            .ok()
            .map(|status| status.exit_code() as i32);
        guard.info.exited = true;
        guard.info.exit_code = code;
        code
    });
    let _ = tx.send(EventEnvelope {
        seq: 0,
        ts: Utc::now().timestamp_millis(),
        session_id: Some(session_id),
        event: Event::TerminalExited {
            terminal_id,
            exit_code,
        },
    });
}

fn kill_pty_child(child: &mut Box<dyn portable_pty::Child + Send + Sync>) {
    #[cfg(unix)]
    if let Some(pid) = child.process_id() {
        let _ = std::process::Command::new("/bin/kill")
            .args(["-HUP", "--", &format!("-{pid}")])
            .status();
        let _ = std::process::Command::new("/bin/kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .status();
    }
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn creates_writes_snapshots_and_closes_terminal() -> Result<(), WorkspaceError> {
        let (tx, mut rx) = broadcast::channel(128);
        let mgr = TerminalManager::new(tx);
        let cwd = std::env::temp_dir();
        let info = mgr.create("s-term", &cwd, 80, 24)?;
        assert_eq!(info.session_id, "s-term");
        assert_eq!(mgr.list("s-term").len(), 1);

        mgr.write(&info.id, &BASE64.encode(b"echo MESH_PTY_READY\n"))?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut saw_marker = false;
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await {
                Ok(Ok(env)) => {
                    if let Event::TerminalOutput {
                        terminal_id,
                        data_base64,
                    } = env.event
                        && terminal_id == info.id
                        && let Ok(bytes) = BASE64.decode(data_base64)
                        && String::from_utf8_lossy(&bytes).contains("MESH_PTY_READY")
                    {
                        saw_marker = true;
                        break;
                    }
                }
                _ => continue,
            }
        }
        assert!(saw_marker, "PTY 应回显 MESH_PTY_READY");
        let (snap, _, _) = mgr.snapshot(&info.id)?;
        let decoded = BASE64
            .decode(snap)
            .map_err(|err| WorkspaceError::Io(err.to_string()))?;
        assert!(String::from_utf8_lossy(&decoded).contains("MESH_PTY_READY"));
        mgr.resize(&info.id, 100, 30)?;
        mgr.close(&info.id)?;
        assert!(mgr.list("s-term").is_empty());
        Ok(())
    }
}
