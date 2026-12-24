//! 双向 JSON-RPC 2.0 客户端（架在 `NdjsonChannel` 之上）。
//!
//! 同时支持：客户端请求/响应、服务端单向通知、以及服务端反向请求（如权限审批）回包，
//! 供 ACP（Antigravity 等标准 ACP CLI）与 Codex `app-server` 共同复用。

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use crate::redact::SecretRedactor;
use crate::stdio::ndjson::{NdjsonChannel, read_stderr_snapshot};
use crate::traits::ProviderError;

const INBOUND_CHANNEL_CAP: usize = 512;

fn apply_redactor(redactor: Option<&SecretRedactor>, text: &str) -> String {
    match redactor {
        Some(f) => f(text),
        None => text.to_owned(),
    }
}

fn trigger_channel_shutdown(weak: &Weak<NdjsonChannel>) {
    if let Some(ch) = weak.upgrade() {
        ch.abort_sync();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move { ch.shutdown().await });
        }
    }
}

/// `JsonRpcClient::launch_with_init` 的启动参数聚合结构。
pub(crate) struct JsonRpcLaunch<'a> {
    pub bin: &'a Path,
    pub args: &'a [String],
    pub cwd: &'a Path,
    pub env: &'a [(String, String)],
    pub init_params: Value,
    pub timeout: Duration,
    pub redactor: Option<SecretRedactor>,
}

/// 只有收到结构合法的错误回执才能认定远端拒绝；本地超时、断链均不确定是否已执行。
#[derive(Debug)]
pub(crate) enum RpcFailure {
    Local(ProviderError),
    Remote(ProviderError),
}

impl From<RpcFailure> for ProviderError {
    fn from(error: RpcFailure) -> Self {
        match error {
            RpcFailure::Local(err) | RpcFailure::Remote(err) => err,
        }
    }
}

type PendingMap = Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value, RpcFailure>>>>>;

/// 已写入管道、等待远端 JSON-RPC 响应的句柄；`Drop` 时自动从 `pending` 表清理。
pub(crate) struct RpcResponseWaiter {
    pending: PendingMap,
    key: String,
    rx: oneshot::Receiver<Result<Value, RpcFailure>>,
}

impl Drop for RpcResponseWaiter {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

impl RpcResponseWaiter {
    /// 等待远端回执（不限时，由调用方按需叠加 `timeout`）。
    pub(crate) async fn wait(mut self) -> Result<Value, RpcFailure> {
        (&mut self.rx).await.map_err(|_| {
            RpcFailure::Local(ProviderError::Process("JSON-RPC 等待响应时通道断开".into()))
        })?
    }
}

/// 入站泵持有客户端强引用，安装前握手被取消时须主动打破循环。
pub(crate) struct ShutdownGuard(Option<Arc<JsonRpcClient>>);

impl ShutdownGuard {
    pub(crate) fn disarm(mut self) {
        self.0.take();
    }
}

impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        if let Some(rpc) = self.0.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move { rpc.shutdown().await });
            } else {
                rpc.closed.store(true, Ordering::SeqCst);
                rpc.channel.abort_sync();
            }
        }
    }
}

/// 从远端收到的非响应入站消息。
#[derive(Debug)]
pub(crate) enum RpcInbound {
    /// 远端单向通知（无 `id`）。
    Notification { method: String, params: Value },
    /// 远端反向请求（有 `id` 与 `method`，例如 `session/request_permission`）。
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// 同步栅栏：确保在此之前入队的所有通知均已被消费者处理完毕。
    Barrier(oneshot::Sender<()>),
    /// 底层管道断开。
    Closed { stderr: String },
}

/// 双向 JSON-RPC 2.0 客户端句柄。
pub(crate) struct JsonRpcClient {
    channel: Arc<NdjsonChannel>,
    next_id: AtomicU64,
    pending: PendingMap,
    inbound_queue: Arc<Mutex<std::collections::VecDeque<RpcInbound>>>,
    inbound_notify: Arc<tokio::sync::Notify>,
    inbound_dead: Arc<AtomicBool>,
    inbound_done: Arc<AtomicBool>,
    inbound_drained: Arc<watch::Sender<bool>>,
    closed: Arc<AtomicBool>,
}

impl JsonRpcClient {
    /// 包装一个已建立的 `NdjsonChannel`，启动后台分派循环。
    pub(crate) fn new(
        channel: NdjsonChannel,
        incoming: mpsc::Receiver<Value>,
    ) -> (Self, mpsc::Receiver<RpcInbound>) {
        Self::with_redactor(channel, incoming, None)
    }

    /// 包装 `NdjsonChannel` 并注入脱敏规则，确保错误与 stderr 在离开传输层前即完成脱敏。
    pub(crate) fn with_redactor(
        channel: NdjsonChannel,
        mut incoming: mpsc::Receiver<Value>,
        redactor: Option<SecretRedactor>,
    ) -> (Self, mpsc::Receiver<RpcInbound>) {
        let channel = Arc::new(channel);
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let (inbound_tx, inbound_rx) = mpsc::channel(INBOUND_CHANNEL_CAP);

        let pending_loop = Arc::clone(&pending);
        let closed_loop = Arc::clone(&closed);
        // 仅持有弱引用与 stderr 句柄，避免超时取消丢弃客户端时循环强引用泄漏子进程。
        let stderr_loop = channel.stderr_handle();
        let mut stderr_done_loop = channel.stderr_done();
        let ch_weak_fwd = Arc::downgrade(&channel);
        let ch_weak_dispatch = Arc::downgrade(&channel);

        // 响应帧直接唤醒 pending（绝不经过 inbound_tx 背压），通知/反向请求经有界内存队列解耦转发，杜绝队头阻塞死锁。
        const MAX_BUFFERED_INBOUND: usize = 4096;
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::<RpcInbound>::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let done = Arc::new(AtomicBool::new(false));
        let q_fwd = Arc::clone(&queue);
        let n_fwd = Arc::clone(&notify);
        let d_fwd = Arc::clone(&done);
        let inbound_dead = Arc::new(AtomicBool::new(false));
        let (inbound_drained_tx, _) = watch::channel(false);
        let inbound_drained = Arc::new(inbound_drained_tx);
        let dead_fwd = Arc::clone(&inbound_dead);
        let dead_dispatch = Arc::clone(&inbound_dead);
        let inbound_fwd = inbound_tx;
        tokio::spawn(async move {
            loop {
                let notified = n_fwd.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let next = q_fwd.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
                if let Some(event) = next {
                    if inbound_fwd.send(event).await.is_err() {
                        dead_fwd.store(true, Ordering::SeqCst);
                        q_fwd.lock().unwrap_or_else(|e| e.into_inner()).clear();
                        trigger_channel_shutdown(&ch_weak_fwd);
                        break;
                    }
                    continue;
                }
                if d_fwd.load(Ordering::SeqCst) {
                    dead_fwd.store(true, Ordering::SeqCst);
                    break;
                }
                notified.await;
            }
        });

        let queue_client = Arc::clone(&queue);
        let notify_client = Arc::clone(&notify);
        let done_client = Arc::clone(&done);

        tokio::spawn(async move {
            let mut overflowed = false;
            let mut consumer_dead = false;
            while let Some(msg) = incoming.recv().await {
                if dead_dispatch.load(Ordering::SeqCst) {
                    consumer_dead = true;
                    break;
                }
                if let Some(event) = dispatch_frame(msg, &pending_loop, redactor.as_ref()) {
                    if dead_dispatch.load(Ordering::SeqCst) {
                        consumer_dead = true;
                        break;
                    }
                    let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                    if q.len() >= MAX_BUFFERED_INBOUND {
                        overflowed = true;
                        break;
                    }
                    q.push_back(event);
                    drop(q);
                    notify.notify_one();
                }
            }
            closed_loop.store(true, Ordering::SeqCst);
            if overflowed || consumer_dead {
                trigger_channel_shutdown(&ch_weak_dispatch);
            }
            // 退出前与 `NdjsonChannel::stderr_snapshot` 保持一致，有界等待尾部 stderr 排空。
            let raw_stderr = read_stderr_snapshot(&stderr_loop, &mut stderr_done_loop, true).await;
            let stderr = apply_redactor(redactor.as_ref(), &raw_stderr);
            let reason = if overflowed {
                "底层常驻进程入站消息积压超限，已断开".to_string()
            } else if consumer_dead {
                "底层常驻进程入站消费端已断开".to_string()
            } else if stderr.is_empty() {
                "底层常驻进程意外退出".to_string()
            } else {
                format!("底层常驻进程退出: {stderr}")
            };
            let map = std::mem::take(&mut *pending_loop.lock().unwrap_or_else(|e| e.into_inner()));
            for (_, waiter) in map {
                let _ = waiter.send(Err(RpcFailure::Local(ProviderError::Process(
                    reason.clone(),
                ))));
            }
            let close_stderr = if (overflowed || consumer_dead) && stderr.is_empty() {
                reason
            } else {
                stderr
            };
            queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(RpcInbound::Closed {
                    stderr: close_stderr,
                });
            done.store(true, Ordering::SeqCst);
            notify.notify_one();
        });

        let client = Self {
            channel,
            next_id: AtomicU64::new(1),
            pending,
            inbound_queue: queue_client,
            inbound_notify: notify_client,
            inbound_dead,
            inbound_done: done_client,
            inbound_drained,
            closed,
        };
        (client, inbound_rx)
    }

    /// 拉起子进程并完成 `initialize` 握手：spawn -> 启动入站泵 -> 带超时握手，失败即回收子进程。
    pub(crate) async fn launch_with_init(
        launch: JsonRpcLaunch<'_>,
        spawn_pump: impl FnOnce(Arc<Self>, mpsc::Receiver<RpcInbound>),
    ) -> Result<(Arc<Self>, Value, ShutdownGuard), ProviderError> {
        let (channel, raw_rx) =
            NdjsonChannel::spawn(launch.bin, launch.args, launch.cwd, launch.env)?;
        let (rpc, inbound_rx) = Self::with_redactor(channel, raw_rx, launch.redactor);
        let rpc = Arc::new(rpc);
        let guard = ShutdownGuard(Some(Arc::clone(&rpc)));
        spawn_pump(Arc::clone(&rpc), inbound_rx);
        match rpc
            .call("initialize", launch.init_params, Some(launch.timeout))
            .await
        {
            Ok(init) => Ok((rpc, init, guard)),
            Err(err) => {
                rpc.shutdown().await;
                guard.disarm();
                Err(err)
            }
        }
    }

    /// 短命探测专用：拉起临时 JSON-RPC 子进程，在统一外层总超时内执行回调，结束或超时后必定回收。
    pub(crate) async fn probe<T>(
        bin: &Path,
        args: &[String],
        cwd: &Path,
        timeout: Duration,
        f: impl AsyncFnOnce(&Self) -> Option<T>,
    ) -> Option<T> {
        let (channel, raw_rx) = NdjsonChannel::spawn(bin, args, cwd, &[]).ok()?;
        let (rpc, mut inbound) = Self::new(channel, raw_rx);
        // 排空探测期间的服务端通知，防止接收端提前关闭触发 `dead_fwd` 误停探测连接。
        let drain = tokio::spawn(async move { while inbound.recv().await.is_some() {} });
        let out = tokio::time::timeout(timeout, f(&rpc)).await.ok().flatten();
        rpc.shutdown().await;
        drain.abort();
        out
    }

    /// 由消费端入站泵退出前调用，通知回合收尾逻辑已消费完尾部通知。
    pub(crate) fn mark_inbound_drained(&self) {
        let _ = self.inbound_drained.send(true);
    }

    /// 回合收尾专用排空：即使管道紧随回包 EOF，仍等在途尾部通知处理完毕再结束回合。
    pub(crate) async fn drain_inbound_on_turn_end(&self) -> Result<(), ProviderError> {
        let wait_rx = {
            let mut q = self.inbound_queue.lock().unwrap_or_else(|e| e.into_inner());
            let pos = if self.inbound_dead.load(Ordering::SeqCst) {
                None
            } else if !self.inbound_done.load(Ordering::SeqCst) {
                Some(q.len())
            } else if matches!(q.back(), Some(RpcInbound::Closed { .. })) {
                Some(q.len() - 1)
            } else {
                None
            };
            pos.map(|idx| {
                let (tx, rx) = oneshot::channel();
                q.insert(idx, RpcInbound::Barrier(tx));
                rx
            })
        };
        if let Some(rx) = wait_rx {
            return self.await_barrier(rx).await;
        }
        let mut drained_rx = self.inbound_drained.subscribe();
        if !*drained_rx.borrow() {
            let _ = tokio::time::timeout(Duration::from_secs(2), drained_rx.wait_for(|d| *d)).await;
        }
        Ok(())
    }

    /// 投递并等待入站同步栅栏，保证此前全部 `Notification` / `Request` 已由 `pump_inbound` 消费完毕。
    pub(crate) async fn flush_inbound(&self) -> Result<(), ProviderError> {
        let wait_rx = {
            let mut q = self.inbound_queue.lock().unwrap_or_else(|e| e.into_inner());
            if self.inbound_dead.load(Ordering::SeqCst) || self.inbound_done.load(Ordering::SeqCst)
            {
                None
            } else {
                let (tx, rx) = oneshot::channel();
                q.push_back(RpcInbound::Barrier(tx));
                Some(rx)
            }
        };
        let Some(rx) = wait_rx else {
            self.shutdown().await;
            return Err(ProviderError::Process(
                "无法确认入站消息已处理完毕，已关闭连接".into(),
            ));
        };
        self.await_barrier(rx).await
    }

    async fn await_barrier(&self, rx: oneshot::Receiver<()>) -> Result<(), ProviderError> {
        self.inbound_notify.notify_one();
        if matches!(
            tokio::time::timeout(Duration::from_secs(2), rx).await,
            Ok(Ok(()))
        ) {
            return Ok(());
        }
        // 不能确认历史已排空时绝不复用这条连接，否则迟到的回放帧可能混入新轮次。
        self.shutdown().await;
        Err(ProviderError::Process(
            "无法确认入站消息已处理完毕，已关闭连接".into(),
        ))
    }

    /// 发送 JSON-RPC 请求并等待匹配响应（可选超时）。
    pub(crate) async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, ProviderError> {
        self.call_detailed(method, params, timeout)
            .await
            .map_err(Into::into)
    }

    /// 同步注册等待项并写帧到管道，写成功才返回响应句柄（供 ACP 原生插话确认写管道成功后再返回）。
    pub(crate) async fn start_call(
        &self,
        method: &str,
        params: Value,
    ) -> Result<RpcResponseWaiter, ProviderError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let key = format!("n:{id}");
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_closed() {
                return Err(ProviderError::Process("JSON-RPC 通道已关闭".into()));
            }
            guard.insert(key.clone(), tx);
        }
        let waiter = RpcResponseWaiter {
            pending: Arc::clone(&self.pending),
            key,
            rx,
        };
        let frame = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        self.channel.send(&frame).await?;
        Ok(waiter)
    }

    pub(crate) async fn call_detailed(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, RpcFailure> {
        let waiter = self
            .start_call(method, params)
            .await
            .map_err(RpcFailure::Local)?;
        match timeout {
            Some(limit) => tokio::time::timeout(limit, waiter.wait())
                .await
                .map_err(|_| {
                    RpcFailure::Local(ProviderError::Process(format!(
                        "JSON-RPC 调用 `{method}` 超时"
                    )))
                })?,
            None => waiter.wait().await,
        }
    }

    /// 发送单向 JSON-RPC 通知（无 `id`）。
    pub(crate) async fn notify(&self, method: &str, params: Value) -> Result<(), ProviderError> {
        self.channel
            .send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await
    }

    /// 回复服务端发起的反向请求（成功结果）。
    pub(crate) async fn reply_ok(&self, id: Value, result: Value) -> Result<(), ProviderError> {
        self.channel
            .send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            .await
    }

    /// 回复服务端发起的反向请求（错误结果）。
    pub(crate) async fn reply_error(
        &self,
        id: Value,
        code: i64,
        message: &str,
    ) -> Result<(), ProviderError> {
        self.channel
            .send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": message },
            }))
            .await
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.channel.is_closed()
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        (!self.is_closed()).then(|| self.channel.pid()).flatten()
    }

    pub(crate) async fn begin_turn(&self) {
        self.channel.begin_turn().await;
    }

    pub(crate) async fn observe_tool_start(&self) {
        self.channel.observe_tool_start().await;
    }

    pub(crate) async fn turn_children(&self) -> Option<mesh_execution::Children> {
        self.channel.turn_children().await
    }

    pub(crate) async fn stderr_snapshot(&self) -> String {
        self.channel.stderr_snapshot().await
    }

    pub(crate) async fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.channel.shutdown().await;
    }
}

fn dispatch_frame(
    msg: Value,
    pending: &PendingMap,
    redactor: Option<&SecretRedactor>,
) -> Option<RpcInbound> {
    let has_method = msg.get("method").and_then(Value::as_str).is_some();
    let id = msg.get("id").filter(|val| !val.is_null()).cloned();

    if has_method {
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        return Some(match id {
            Some(req_id) => RpcInbound::Request {
                id: req_id,
                method,
                params,
            },
            None => RpcInbound::Notification { method, params },
        });
    }

    let resp_id = id?;
    let key = id_key(&resp_id);
    let waiter = pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key)?;
    if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
        let detail = apply_redactor(redactor, &format_rpc_error(err));
        let failure = if err.get("code").and_then(Value::as_i64) == Some(-32601) {
            ProviderError::Unsupported(detail)
        } else {
            ProviderError::Process(detail)
        };
        let failure = if err.get("code").and_then(Value::as_i64).is_some()
            && err.get("message").and_then(Value::as_str).is_some()
        {
            RpcFailure::Remote(failure)
        } else {
            RpcFailure::Local(failure)
        };
        let _ = waiter.send(Err(failure));
    } else {
        let result = msg.get("result").cloned().unwrap_or(Value::Null);
        let _ = waiter.send(Ok(result));
    }
    None
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(text) => format!("s:{text}"),
        Value::Number(num) => format!("n:{num}"),
        other => format!("o:{other}"),
    }
}

fn format_rpc_error(err: &Value) -> String {
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("JSON-RPC 请求失败");
    let detail = err
        .get("data")
        .and_then(|data| data.get("message"))
        .and_then(Value::as_str);
    match detail {
        Some(detail) if !detail.is_empty() && detail != message => format!("{message}: {detail}"),
        _ => message.to_string(),
    }
}

#[cfg(test)]
#[path = "jsonrpc_tests.rs"]
mod tests;
