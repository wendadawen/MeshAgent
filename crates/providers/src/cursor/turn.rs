//! 单轮 Cursor 子进程：拉起 CLI、按行解析，并在 `result` 后主动回收，避免管道不关闭卡死。

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mesh_protocol::PermissionMode;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::{Mutex, Notify, mpsc};

use crate::traits::{DriverEvent, ProviderError};

use super::cli::{self, build_turn_args, configure_cmd, read_limited, utf8_path};
use super::wire::WireParser;

const RESULT_DRAIN: Duration = Duration::from_millis(50);

type StdoutLines = tokio::io::Lines<BufReader<ChildStdout>>;

#[derive(Clone)]
struct TurnCtrl {
    cancel: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl TurnCtrl {
    fn new() -> Self {
        Self {
            cancel: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
        }
    }
}

struct Fed {
    alive: bool,
    result: bool,
}

pub(crate) struct CursorState {
    bin: PathBuf,
    cwd: PathBuf,
    external_id: Mutex<Option<String>>,
    model: Mutex<String>,
    permission: Mutex<PermissionMode>,
    env: Vec<(String, String)>,
    events: mpsc::UnboundedSender<DriverEvent>,
    child: Mutex<Option<Child>>,
    turn: Mutex<Option<TurnCtrl>>,
    stopped: AtomicBool,
}

impl CursorState {
    pub(crate) fn new(
        bin: PathBuf,
        cwd: PathBuf,
        external_id: Option<String>,
        model: String,
        permission: PermissionMode,
        env: Vec<(String, String)>,
        events: mpsc::UnboundedSender<DriverEvent>,
    ) -> Arc<Self> {
        Arc::new(Self {
            bin,
            cwd,
            external_id: Mutex::new(external_id),
            model: Mutex::new(model),
            permission: Mutex::new(permission),
            env,
            events,
            child: Mutex::new(None),
            turn: Mutex::new(None),
            stopped: AtomicBool::new(false),
        })
    }

    pub(crate) fn mark_stopped(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    pub(crate) async fn set_model(&self, model: &str) -> Result<(), ProviderError> {
        *self.model.lock().await = model.to_string();
        Ok(())
    }

    pub(crate) async fn set_permission(
        &self,
        permission: PermissionMode,
    ) -> Result<(), ProviderError> {
        *self.permission.lock().await = permission;
        Ok(())
    }

    pub(crate) async fn interrupt(&self) -> Result<(), ProviderError> {
        if let Some(ctrl) = self.turn.lock().await.as_ref().cloned() {
            ctrl.cancel.store(true, Ordering::SeqCst);
            ctrl.notify.notify_waiters();
        }
        reap(&self.child).await;
        Ok(())
    }

    pub(crate) async fn send_turn(self: &Arc<Self>, text: &str) -> Result<(), ProviderError> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        let ctrl = TurnCtrl::new();
        {
            let mut slot = self.turn.lock().await;
            if slot.is_some() {
                return Err(ProviderError::Process("当前已有轮次在执行".into()));
            }
            *slot = Some(ctrl.clone());
        }
        let cwd = match utf8_path(&self.cwd) {
            Ok(cwd) => cwd,
            Err(err) => {
                clear_turn(self, &ctrl).await;
                return Err(err);
            }
        };
        let external_id = self.external_id.lock().await.clone();
        let has_session = external_id.is_some();
        let model = self.model.lock().await.clone();
        let permission = *self.permission.lock().await;
        let args = build_turn_args(external_id.as_deref(), &model, &cwd, permission, text);
        let mut command = Command::new(&self.bin);
        command
            .args(&args)
            .current_dir(&self.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        configure_cmd(&mut command, &self.env);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                clear_turn(self, &ctrl).await;
                return Err(ProviderError::Process(format!(
                    "启动 Cursor CLI 失败: {err}"
                )));
            }
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (Some(stdout), Some(stderr)) = (stdout, stderr) else {
            let _ = child.kill().await;
            let _ = child.wait().await;
            clear_turn(self, &ctrl).await;
            return Err(ProviderError::Process(
                "无法连接 Cursor CLI 的输出管道".into(),
            ));
        };
        *self.child.lock().await = Some(child);
        if ctrl.cancel.load(Ordering::SeqCst) {
            reap(&self.child).await;
            clear_turn(self, &ctrl).await;
            let _ = self.events.send(interrupted());
            return Ok(());
        }
        let state = Arc::clone(self);
        tokio::spawn(async move {
            pump(state, stdout, stderr, ctrl, has_session).await;
        });
        Ok(())
    }
}

async fn pump(
    state: Arc<CursorState>,
    stdout: ChildStdout,
    stderr: ChildStderr,
    ctrl: TurnCtrl,
    has_session: bool,
) {
    let mut stderr_task = tokio::spawn(read_limited(stderr, 8 * 1024));
    let mut reader = BufReader::new(stdout).lines();
    let mut parser = WireParser::new(has_session);
    // 暂存本轮结束事件，待子进程回收且轮次锁释放后再发出，避免队列下一轮抢跑撞锁。
    let mut pending_finish: Option<DriverEvent> = None;
    let mut channel_alive = true;
    loop {
        tokio::select! {
            biased;
            _ = until_cancelled(&ctrl) => break,
            next = reader.next_line() => {
                match next {
                    Ok(Some(line)) => {
                        let fed = push_line(&state, &mut parser, &mut pending_finish, &line).await;
                        if !fed.alive {
                            channel_alive = false;
                            break;
                        }
                        if fed.result {
                            drain_stdout(&state, &mut reader, &mut parser, &mut pending_finish).await;
                            break;
                        }
                    }
                    _ => break,
                }
            }
        }
    }
    reap(&state.child).await;
    let stderr_text = take_stderr(&mut stderr_task).await;
    clear_turn(&state, &ctrl).await;
    if !channel_alive {
        return;
    }
    let finish = pending_finish.unwrap_or_else(|| {
        let error = if ctrl.cancel.load(Ordering::SeqCst) {
            "已打断".to_string()
        } else {
            failure_message(&stderr_text)
        };
        DriverEvent::TurnFinished {
            ok: false,
            error: Some(error),
        }
    });
    let _ = state.events.send(finish);
}

async fn drain_stdout(
    state: &CursorState,
    reader: &mut StdoutLines,
    parser: &mut WireParser,
    pending_finish: &mut Option<DriverEvent>,
) {
    let deadline = tokio::time::Instant::now() + RESULT_DRAIN;
    loop {
        let rest = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rest.is_zero() {
            break;
        }
        match tokio::time::timeout(rest, reader.next_line()).await {
            Ok(Ok(Some(line))) => {
                let fed = push_line(state, parser, pending_finish, &line).await;
                if !fed.alive {
                    break;
                }
            }
            _ => break,
        }
    }
}

async fn push_line(
    state: &CursorState,
    parser: &mut WireParser,
    pending_finish: &mut Option<DriverEvent>,
    line: &str,
) -> Fed {
    let (batch, result) = parser.push_line(line);
    for event in batch {
        if let DriverEvent::ExternalId { external_id } = &event {
            *state.external_id.lock().await = Some(external_id.clone());
        }
        if matches!(event, DriverEvent::TurnFinished { .. }) {
            *pending_finish = Some(event);
            continue;
        }
        if state.events.send(event).is_err() {
            return Fed {
                alive: false,
                result,
            };
        }
    }
    Fed {
        alive: true,
        result,
    }
}

async fn reap(slot: &Mutex<Option<Child>>) {
    let child = slot.lock().await.take();
    if let Some(mut child) = child {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

async fn clear_turn(state: &CursorState, ctrl: &TurnCtrl) {
    let mut slot = state.turn.lock().await;
    let same = match slot.as_ref() {
        Some(current) => Arc::ptr_eq(&current.notify, &ctrl.notify),
        None => false,
    };
    if same {
        *slot = None;
    }
}

async fn until_cancelled(ctrl: &TurnCtrl) {
    loop {
        if ctrl.cancel.load(Ordering::SeqCst) {
            return;
        }
        let notified = ctrl.notify.notified();
        tokio::pin!(notified);
        if ctrl.cancel.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }
}

async fn take_stderr(task: &mut tokio::task::JoinHandle<String>) -> String {
    tokio::select! {
        result = &mut *task => result.unwrap_or_default(),
        _ = tokio::time::sleep(Duration::from_secs(1)) => {
            task.abort();
            String::new()
        }
    }
}

fn interrupted() -> DriverEvent {
    DriverEvent::TurnFinished {
        ok: false,
        error: Some("已打断".into()),
    }
}

fn failure_message(stderr: &str) -> String {
    let stderr = stderr.trim();
    if stderr.is_empty() {
        return "Cursor CLI 结束但未返回 result".into();
    }
    let clipped = cli::strip_noise(stderr);
    let clipped: String = clipped.chars().take(500).collect();
    format!("Cursor CLI 失败: {clipped}")
}
