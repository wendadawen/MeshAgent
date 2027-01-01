//! 按行分帧的双向 JSON（NDJSON）通道。
//!
//! 既可直接供 Claude Code 双向 `stream-json` 复用，也作为 `jsonrpc` 层的底层帧通道。

use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{Mutex, watch};
use tracing::debug;

#[cfg(test)]
pub(crate) use super::ndjson_io::test_bounded_channel;
pub(crate) use super::ndjson_io::{BoundedRx, read_stderr_snapshot};
use super::ndjson_io::{
    LineRead, STDERR_DRAIN, append_stderr_bytes, bounded_channel, collect_stderr,
    read_bounded_line, reap_child_sync, sanitize_lone_surrogates,
};
use crate::process::spawn_piped;
use crate::traits::ProviderError;

/// 单行 NDJSON 上限（16 MiB），防止恶意或异常超长输出撑爆内存。
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
const OVERSIZED_LINE_REASON: &str = "NDJSON 单行超过 16 MiB 上限，已主动断开通道";
/// 单行缓冲回缩阈值，读过超大行（如图片）后释放闲置堆内存。
const SHRINK_BUF_THRESHOLD: usize = 64 * 1024;
/// 入站有界通道容量与字节预算上限，对失控高噪音或大帧 CLI 施加双重背压避免 OOM。
const INBOUND_CHANNEL_CAP: usize = 512;
const INBOUND_BYTES_CAP: usize = 32 * 1024 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const WRITER_CLOSE_TIMEOUT: Duration = Duration::from_millis(300);
/// `BrokenPipe` 放行 stdout 排空后的有界看门狗时长（与 `HANDSHAKE_ERROR_WAIT` 对齐），防孙进程占住 stdout FD 僵死。
const BROKEN_PIPE_DRAIN_GRACE: Duration = Duration::from_millis(500);

type BoxWriter = Box<dyn AsyncWrite + Send + Unpin>;

struct TurnProcesses {
    before: Arc<mesh_execution::Children>,
    samples: Option<ToolSamples>,
}

/// 仅驱动确认工具启动时消耗额度；密集并发工具共享一次快照。
#[derive(Default)]
struct ToolSamples {
    last_sample: Option<Instant>,
    count: u8,
}

impl ToolSamples {
    const LIMIT: u8 = 8;

    fn take(&mut self, now: Instant) -> bool {
        if self.count >= Self::LIMIT
            || self
                .last_sample
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(5))
        {
            return false;
        }
        self.last_sample = Some(now);
        self.count += 1;
        true
    }
}

/// 写帧中途被外层取消（如短 `timeout` drop）时的 RAII 熔断守卫：立即释放受损 writer、置关闭并后台回收子进程。
struct WriteGuard<'a> {
    guard: tokio::sync::MutexGuard<'a, Option<BoxWriter>>,
    channel: &'a NdjsonChannel,
    armed: bool,
}

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            *self.guard = None;
            self.channel.abort_sync();
        }
    }
}

/// 常驻双向 NDJSON 通道句柄。
pub(crate) struct NdjsonChannel {
    writer: Mutex<Option<BoxWriter>>,
    child: Arc<StdMutex<Option<Child>>>,
    pid: Option<u32>,
    turn: Arc<Mutex<Option<TurnProcesses>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_done: watch::Receiver<bool>,
    closed: Arc<AtomicBool>,
    writer_dead: Arc<AtomicBool>,
    shutdown_tx: watch::Sender<bool>,
    write_timeout: Duration,
    broken_pipe_grace: Duration,
}

impl Drop for NdjsonChannel {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self.shutdown_tx.send(true);
        if let Ok(mut guard) = self.writer.try_lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.child.try_lock()
            && let Some(child) = guard.take()
        {
            reap_child_sync(child);
        }
    }
}

impl NdjsonChannel {
    /// 拉起常驻或探测用 NDJSON 子进程（独立进程组，drop 时自动回收）。
    pub(crate) fn spawn(
        bin: &Path,
        args: &[String],
        cwd: &Path,
        extra_env: &[(String, String)],
    ) -> Result<(Self, BoundedRx<Value>), ProviderError> {
        let mut child = spawn_piped(bin, args, cwd, extra_env)?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (Some(stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else {
            if let Some(pid) = child.id() {
                mesh_execution::kill_process_group_now(pid);
            }
            let _ = child.start_kill();
            return Err(ProviderError::Process(
                "无法连接子进程的标准输入/输出管道".into(),
            ));
        };
        Ok(Self::from_parts(
            Box::new(stdin),
            stdout,
            Some(stderr),
            Some(child),
            WRITE_TIMEOUT,
        ))
    }

    /// 基于任意异步读写流构造通道（供单测使用内存双工流，无需拉起外部子进程）。
    #[cfg(test)]
    pub(crate) fn from_streams<W, R>(writer: W, reader: R) -> (Self, BoundedRx<Value>)
    where
        W: AsyncWrite + Send + Unpin + 'static,
        R: AsyncRead + Send + Unpin + 'static,
    {
        Self::from_parts(
            Box::new(writer),
            reader,
            None::<tokio::io::Empty>,
            None,
            WRITE_TIMEOUT,
        )
    }

    fn from_parts<R, E>(
        writer: BoxWriter,
        reader: R,
        stderr_pipe: Option<E>,
        child: Option<Child>,
        write_timeout: Duration,
    ) -> (Self, BoundedRx<Value>)
    where
        R: AsyncRead + Send + Unpin + 'static,
        E: AsyncRead + Send + Unpin + 'static,
    {
        let (tx, rx) = bounded_channel(INBOUND_CHANNEL_CAP, INBOUND_BYTES_CAP);
        let closed = Arc::new(AtomicBool::new(false));
        let writer_dead = Arc::new(AtomicBool::new(false));
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let oversized_flag = Arc::new(AtomicBool::new(false));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let (drained, stderr_done) = watch::channel(false);
        let stderr_oversize = Arc::clone(&stderr);
        let stderr_oversize_flag = Arc::clone(&oversized_flag);
        let reader_oversize_flag = Arc::clone(&oversized_flag);
        let stderr_task = stderr_pipe.map(|pipe| {
            tokio::spawn(collect_stderr(
                pipe,
                Arc::clone(&stderr),
                stderr_oversize_flag,
            ))
        });

        let pid = child.as_ref().and_then(Child::id);
        let child_slot = Arc::new(StdMutex::new(child));
        if pid.is_some() {
            watch_root(Arc::clone(&child_slot), shutdown_tx.clone());
        }
        let closed_reader = Arc::clone(&closed);
        let shutdown_tx_reader = shutdown_tx.clone();
        let child_reaper = Arc::clone(&child_slot);
        let turn = Arc::new(Mutex::new(None));
        let reader_turn = Arc::clone(&turn);
        tokio::spawn(async move {
            let mut buf_reader = BufReader::new(reader);
            let mut raw = Vec::new();
            let mut cancelled = false;
            loop {
                raw.clear();
                if raw.capacity() > SHRINK_BUF_THRESHOLD {
                    raw.shrink_to(SHRINK_BUF_THRESHOLD);
                }
                let read = tokio::select! {
                    biased;
                    _ = wait_closed(&mut shutdown_rx) => {
                        cancelled = true;
                        break;
                    }
                    res = read_bounded_line(&mut buf_reader, &mut raw, MAX_LINE_BYTES) => res,
                };
                match read {
                    Ok(LineRead::Eof) | Err(_) => break,
                    Ok(LineRead::Oversized) => {
                        reader_oversize_flag.store(true, Ordering::SeqCst);
                        append_stderr_bytes(&stderr_oversize, OVERSIZED_LINE_REASON.as_bytes())
                            .await;
                        // 立即置关闭并广播 shutdown_tx，避免在途 send() 傻等 write_timeout。
                        closed_reader.store(true, Ordering::SeqCst);
                        let _ = shutdown_tx_reader.send(true);
                        tracing::warn!(
                            "NDJSON 单行超过 {MAX_LINE_BYTES} 字节上限，断开通道防协议永久挂起"
                        );
                        break;
                    }
                    Ok(LineRead::Line) => {}
                }
                let line = String::from_utf8_lossy(&raw);
                let trimmed = line
                    .trim_start_matches(|c: char| {
                        c.is_whitespace() || c == '\u{feff}' || c == '\u{fffd}'
                    })
                    .trim_end();
                if trimmed.is_empty() {
                    continue;
                }
                let wire_bytes = trimmed.len().max(1);
                let sanitized = sanitize_lone_surrogates(trimmed);
                match serde_json::from_str::<Value>(sanitized.as_ref()) {
                    Ok(value) => {
                        let permit = tokio::select! {
                            biased;
                            _ = wait_closed(&mut shutdown_rx) => {
                                cancelled = true;
                                break;
                            }
                            perm = tx.acquire_permit(wire_bytes) => perm,
                        };
                        let sent = tokio::select! {
                            biased;
                            _ = wait_closed(&mut shutdown_rx) => {
                                cancelled = true;
                                break;
                            }
                            res = tx.send_with_permit(value, wire_bytes, permit) => res,
                        };
                        if sent.is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        debug!("忽略非 JSON 输出行: {err}");
                    }
                }
            }
            closed_reader.store(true, Ordering::SeqCst);
            let _ = shutdown_tx_reader.send(true);
            drop(buf_reader);
            // 主动关闭时先关闭 tx 送达完成信号；任何退出路径（含接收端提前丢弃）均须回收子进程并等待 stderr 排空。
            let mut tx = Some(tx);
            if cancelled {
                tx.take();
            }
            reap_child(&child_reaper, &reader_turn).await;
            if let Some(mut task) = stderr_task
                && tokio::time::timeout(STDERR_DRAIN, &mut task).await.is_err()
            {
                task.abort();
            }
            drained.send_replace(true);
            drop(tx);
        });

        let channel = Self {
            writer: Mutex::new(Some(writer)),
            child: child_slot,
            pid,
            turn,
            stderr,
            stderr_done,
            closed,
            writer_dead,
            shutdown_tx,
            write_timeout,
            broken_pipe_grace: BROKEN_PIPE_DRAIN_GRACE,
        };
        (channel, rx)
    }

    #[cfg(test)]
    fn set_broken_pipe_grace(&mut self, grace: Duration) {
        self.broken_pipe_grace = grace;
    }

    pub(crate) async fn begin_turn(&self) {
        // 采样中或采样失败时保留停机名单，禁止拿上一轮基线打断本轮。
        let previous = self.turn.lock().await.as_mut().map(|turn| {
            turn.samples = None;
            Arc::clone(&turn.before)
        });
        let before = mesh_execution::Children::capture_turn(self.pid(), previous.as_deref()).await;
        let mut turn = self.turn.lock().await;
        if !self.is_closed()
            && let Some(before) = before
        {
            *turn = Some(TurnProcesses {
                before: Arc::new(before),
                samples: Some(ToolSamples::default()),
            });
        }
    }

    /// 驱动只提供采样时机，进程归属由执行层验证，不接收协议中的 PID；
    /// 锁内只取基线句柄并消耗采样配额，锁外执行 `/bin/ps` 采样，不阻塞 `begin_turn`/`turn_children`/`reap_child`。
    pub(crate) async fn observe_tool_start(&self) {
        let before = {
            let mut guard = self.turn.lock().await;
            guard.as_mut().and_then(|turn| {
                turn.samples
                    .as_mut()?
                    .take(Instant::now())
                    .then(|| Arc::clone(&turn.before))
            })
        };
        if let Some(before) = before {
            let _ = before.since().await;
        }
    }

    fn clone_turn_baseline(slot: &Option<TurnProcesses>) -> Option<Arc<mesh_execution::Children>> {
        slot.as_ref()
            .filter(|t| t.samples.is_some())
            .map(|turn| Arc::clone(&turn.before))
    }

    /// 只读克隆本轮子进程快照计算增量，不清空 `self.turn`，确保打断超时后二段强停仍可完整回收。
    pub(crate) async fn turn_children(&self) -> Option<mesh_execution::Children> {
        let before = Self::clone_turn_baseline(&*self.turn.lock().await)?;
        before.since().await
    }

    /// 发送一条 JSON 消息（单行序列化 + `\n` + flush，带写超时防卡死管道永久挂起）。
    pub(crate) async fn send(&self, value: &Value) -> Result<(), ProviderError> {
        if self.is_closed() {
            return Err(ProviderError::Process("底层子进程通道已关闭".into()));
        }
        if self.writer_dead.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("底层子进程输入管道已关闭".into()));
        }
        let mut line = serde_json::to_string(value)
            .map_err(|err| ProviderError::Process(format!("序列化 JSON 消息失败: {err}")))?;
        line.push('\n');

        let mut shutdown_rx = self.shutdown_tx.subscribe();
        let mut guard = tokio::select! {
            biased;
            _ = wait_closed(&mut shutdown_rx) => {
                return Err(ProviderError::Process("底层子进程通道已关闭".into()));
            }
            locked = tokio::time::timeout(self.write_timeout, self.writer.lock()) => match locked {
                Ok(guard) => guard,
                Err(_) => {
                    self.shutdown().await;
                    return Err(ProviderError::Process("等待子进程输入管道锁超时".into()));
                }
            }
        };
        if self.is_closed() {
            *guard = None;
            return Err(ProviderError::Process("底层子进程通道已关闭".into()));
        }
        // 外层短 timeout 取消写帧时同步销毁 writer 并熔断连接，避免半截残帧留在存活管道。
        let mut write_guard = WriteGuard {
            guard,
            channel: self,
            armed: true,
        };
        enum SendErr {
            Closed(String),
            BrokenPipe(String),
            Shutdown(String),
        }
        let outcome = {
            let Some(writer) = write_guard.guard.as_mut() else {
                write_guard.armed = false;
                drop(write_guard);
                // `BrokenPipe` 已标记 writer_dead 并挂起排空看门狗，二次写入不可立即 shutdown 丢尾帧。
                if !self.writer_dead.load(Ordering::SeqCst) {
                    self.shutdown().await;
                }
                return Err(ProviderError::Process("底层子进程输入管道已关闭".into()));
            };
            tokio::select! {
                biased;
                _ = wait_closed(&mut shutdown_rx) => Err(SendErr::Closed("底层子进程通道已关闭".into())),
                res = tokio::time::timeout(self.write_timeout, async {
                    writer.write_all(line.as_bytes()).await?;
                    writer.flush().await
                }) => match res {
                    Ok(Ok(())) => Ok(()),
                    // `BrokenPipe` 仅置空 writer 并挂有界看门狗，放行 stdout 排空至 EOF。
                    Ok(Err(err)) if err.kind() == std::io::ErrorKind::BrokenPipe => {
                        Err(SendErr::BrokenPipe(format!("写入子进程失败: {err}")))
                    }
                    Ok(Err(err)) => Err(SendErr::Shutdown(format!("写入子进程失败: {err}"))),
                    Err(_) => Err(SendErr::Shutdown("写入子进程输入管道超时".into())),
                }
            }
        };
        write_guard.armed = false;
        let Err(err) = outcome else {
            return Ok(());
        };
        // 先释放受损 writer 与互斥锁，再按错误类别触发看门狗或统一 shutdown，避免争锁。
        *write_guard.guard = None;
        self.writer_dead.store(true, Ordering::SeqCst);
        drop(write_guard);
        let msg = match err {
            SendErr::Closed(msg) => msg,
            SendErr::BrokenPipe(msg) => {
                self.spawn_broken_pipe_watchdog();
                msg
            }
            SendErr::Shutdown(msg) => {
                self.shutdown().await;
                msg
            }
        };
        Err(ProviderError::Process(msg))
    }

    fn spawn_broken_pipe_watchdog(&self) {
        let (closed, shutdown_tx) = (Arc::clone(&self.closed), self.shutdown_tx.clone());
        let (mut shutdown_rx, mut stderr_done) =
            (self.shutdown_tx.subscribe(), self.stderr_done.clone());
        let grace = self.broken_pipe_grace;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let done = async {
                    tokio::select! {
                        biased;
                        _ = wait_closed(&mut shutdown_rx) => {}
                        _ = stderr_done.wait_for(|&ready| ready) => {}
                    }
                };
                if tokio::time::timeout(grace, done).await.is_err()
                    && !closed.load(Ordering::SeqCst)
                {
                    closed.store(true, Ordering::SeqCst);
                    let _ = shutdown_tx.send(true);
                }
            });
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub(crate) fn is_writable(&self) -> bool {
        !self.is_closed() && !self.writer_dead.load(Ordering::SeqCst)
    }

    /// 返回当前存活子进程的 OS PID；通道已关闭或无子进程时为空。
    pub(crate) fn pid(&self) -> Option<u32> {
        (!self.is_closed()).then_some(self.pid).flatten()
    }

    /// 供 `JsonRpcClient` 后台分派任务仅持有 stderr 句柄而不持有整条 `NdjsonChannel`，打破引用闭环。
    pub(crate) fn stderr_handle(&self) -> Arc<Mutex<Vec<u8>>> {
        Arc::clone(&self.stderr)
    }

    /// 供 `JsonRpcClient` 退出收尾时有界等待尾部 stderr 排空。
    pub(crate) fn stderr_done(&self) -> watch::Receiver<bool> {
        self.stderr_done.clone()
    }

    pub(crate) async fn stderr_snapshot(&self) -> String {
        let mut done = self.stderr_done.clone();
        read_stderr_snapshot(&self.stderr, &mut done, self.is_closed()).await
    }

    /// 供无 Tokio runtime 的析构兜底路径同步标记关闭并触发读端退出。
    pub(crate) fn abort_sync(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self.shutdown_tx.send(true);
    }

    /// 供 `Drop` 兜底路径同步关闭通道并在持 `child` 锁确认尚未 `wait()` 回收时强杀进程组，
    /// 避免先置关闭导致 `pid()` 返回 `None` 及向已复用 PID 误发信号的 TOCTOU 竞态。
    pub(crate) fn abort_and_kill_sync(&self) {
        self.abort_sync();
        if let Ok(guard) = self.child.try_lock()
            && let Some(child) = guard.as_ref()
            && let Some(pid) = child.id()
        {
            mesh_execution::kill_process_group_now(pid);
        }
    }

    /// 幂等关闭连接：先广播停止信号并关闭 stdin 写端（允许优雅 EOF 退出），再回收子进程。
    pub(crate) async fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self.shutdown_tx.send(true);
        if let Ok(mut guard) = tokio::time::timeout(WRITER_CLOSE_TIMEOUT, self.writer.lock()).await
        {
            *guard = None;
        }
        if self.pid.is_some() {
            let mut done = self.stderr_done.clone();
            let _ = done.wait_for(|&drained| drained).await;
        }
    }
}

/// 等待根进程退出，与读管道并行。每次轮询后立即归还句柄，保留同步析构能力。
fn watch_root(child: Arc<StdMutex<Option<Child>>>, shutdown: watch::Sender<bool>) {
    let mut stop = shutdown.subscribe();
    tokio::spawn(async move {
        let exit = std::future::poll_fn(|cx| {
            let mut guard = child
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(child) = guard.as_mut() else {
                return std::task::Poll::Ready(());
            };
            std::pin::pin!(child.wait()).poll(cx).map(|_| ())
        });
        tokio::select! {
            biased;
            _=wait_closed(&mut stop)=>return,
            _=exit=>{}
        }
        // 只限制根进程已退后的尾帧排空时间，正常回合没有时限。
        if tokio::time::timeout(BROKEN_PIPE_DRAIN_GRACE, wait_closed(&mut stop))
            .await
            .is_err()
        {
            let _ = shutdown.send(true);
        }
    });
}

/// 唯一异步收尾入口。根进程已 wait 时 execution 仅按已验证身份回收后代。
async fn reap_child(child: &StdMutex<Option<Child>>, turn: &Mutex<Option<TurnProcesses>>) {
    let owned = child
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let turn = turn.lock().await.take();
    if let Some(mut child) = owned {
        mesh_execution::terminate_with_turn(&mut child, turn.as_ref().map(|t| t.before.as_ref()))
            .await;
    }
}

async fn wait_closed(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&closed| closed).await;
}

#[cfg(test)]
#[path = "ndjson_tests.rs"]
mod tests;
