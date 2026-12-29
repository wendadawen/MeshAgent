//! JSON-RPC 2.0 协议类型、响应等待守卫、握手清理护栏与入站帧分派辅助。

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{Notify, oneshot};

use super::jsonrpc::JsonRpcClient;
use super::ndjson_io::{BoundedRx, BoundedTx};
use crate::redact::SecretRedactor;
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::ProviderError;

pub(super) const MAX_BUFFERED_INBOUND: usize = 4096;
pub(super) const MAX_BUFFERED_INBOUND_BYTES: usize = 32 * 1024 * 1024;
pub(super) type PendingMap =
    Arc<Mutex<HashMap<String, (oneshot::Sender<(Result<Value, RpcFailure>, u64)>, bool)>>>;

/// 入站有界缓冲队列与终态标记统一受同一短锁保护，杜绝 `Closed`/`done`/`dead` 跨锁竞态。
/// `items` 携带单调递增入队序号与估算字节数，既支持精确锚定回合栅栏，也防御大帧洪泛 OOM。
#[derive(Default)]
pub(super) struct InboundQueueState {
    pub(super) items: VecDeque<(u64, RpcInbound, usize)>,
    pub(super) buffered_bytes: usize,
    pub(super) next_seq: u64,
    pub(super) last_turn_response_seq: Option<u64>,
    /// 当 `session/prompt` 成功响应先于迟到通知到达时，暂缓转发 `seq > anchor` 的入站帧，
    /// 直至 `drain_inbound_on_turn_end()` 锚定栅栏后再放行（V50-633）。
    pub(super) response_fence_seq: Option<u64>,
    pub(super) done: bool,
    pub(super) dead: bool,
    pub(super) overflowed: bool,
    pub(super) consumer_dropped: bool,
}

pub(super) fn estimate_inbound_bytes(ev: &RpcInbound) -> usize {
    match ev {
        RpcInbound::Notification { method, params } => method
            .len()
            .saturating_add(crate::json_util::estimate_json_bytes(params)),
        RpcInbound::Request { id, method, params } => method
            .len()
            .saturating_add(crate::json_util::estimate_json_bytes(id))
            .saturating_add(crate::json_util::estimate_json_bytes(params)),
        RpcInbound::Barrier(_) | RpcInbound::Closed { .. } => 0,
    }
}

pub(super) fn spawn_inbound_forwarder(
    queue: Arc<Mutex<InboundQueueState>>,
    notify: Arc<Notify>,
    inbound_tx: BoundedTx<RpcInbound>,
    ch_weak: Weak<NdjsonChannel>,
) {
    tokio::spawn(async move {
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let next = {
                let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                let fenced = matches!(
                    (q.response_fence_seq, q.items.front()),
                    (Some(anchor), Some((seq, ev, _)))
                        if *seq > anchor && !matches!(ev, RpcInbound::Barrier(_) | RpcInbound::Closed { .. })
                );
                if fenced {
                    None
                } else {
                    match q.items.pop_front() {
                        Some((_, event, bytes)) => {
                            q.buffered_bytes = q.buffered_bytes.saturating_sub(bytes);
                            Some((event, bytes))
                        }
                        None if q.done => {
                            q.dead = true;
                            break;
                        }
                        None => None,
                    }
                }
            };
            if let Some((event, bytes)) = next {
                let permit = if bytes == 0 {
                    None
                } else {
                    tokio::select! {
                        biased;
                        _ = inbound_tx.closed() => {
                            {
                                let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                                q.dead = true;
                                q.consumer_dropped = true;
                                q.items.clear();
                                q.buffered_bytes = 0;
                            }
                            trigger_channel_shutdown(&ch_weak);
                            break;
                        }
                        perm = inbound_tx.acquire_permit(bytes) => perm,
                    }
                };
                if inbound_tx.send_with_permit(event, permit).await.is_err() {
                    {
                        let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                        q.dead = true;
                        q.consumer_dropped = true;
                        q.items.clear();
                        q.buffered_bytes = 0;
                    }
                    trigger_channel_shutdown(&ch_weak);
                    break;
                }
                continue;
            }
            notified.await;
        }
    });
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

/// 已写入管道、等待远端 JSON-RPC 响应的句柄；`Drop` 时自动从 `pending` 表清理。
pub(crate) struct RpcResponseWaiter {
    pub(super) pending: PendingMap,
    pub(super) key: String,
    pub(super) rx: oneshot::Receiver<(Result<Value, RpcFailure>, u64)>,
    pub(super) inbound_state: Option<Arc<Mutex<InboundQueueState>>>,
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
        let (result, resp_seq) = (&mut self.rx).await.map_err(|_| {
            RpcFailure::Local(ProviderError::Process("JSON-RPC 等待响应时通道断开".into()))
        })?;
        if result.is_ok()
            && let Some(state) = &self.inbound_state
        {
            state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last_turn_response_seq = Some(resp_seq);
        }
        result
    }
}

/// 入站泵持有客户端强引用，安装前握手被取消时须主动打破循环。
pub(crate) struct ShutdownGuard(pub(super) Option<Arc<JsonRpcClient>>);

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
                rpc.abort_and_kill_sync();
            }
        }
    }
}

impl JsonRpcClient {
    /// 拉起子进程并完成 `initialize` 握手：spawn -> 启动入站泵 -> 带超时握手，失败即回收子进程。
    pub(crate) async fn launch_with_init(
        launch: JsonRpcLaunch<'_>,
        spawn_pump: impl FnOnce(Arc<Self>, BoundedRx<RpcInbound>),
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
        // 排空探测期间的服务端通知，防止接收端提前关闭触发 `consumer_dropped` 误停探测连接。
        let drain = tokio::spawn(async move { while inbound.recv().await.is_some() {} });
        let out = tokio::time::timeout(timeout, f(&rpc)).await.ok().flatten();
        rpc.shutdown().await;
        drain.abort();
        out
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

pub(super) fn apply_redactor(redactor: Option<&SecretRedactor>, text: &str) -> String {
    match redactor {
        Some(f) => f(text),
        None => text.to_owned(),
    }
}

pub(super) fn trigger_channel_shutdown(weak: &Weak<NdjsonChannel>) {
    if let Some(ch) = weak.upgrade() {
        ch.abort_sync();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move { ch.shutdown().await });
        }
    }
}

fn build_rpc_failure(err: &Value, redactor: Option<&SecretRedactor>) -> RpcFailure {
    let detail = apply_redactor(redactor, &format_rpc_error(err));
    let failure = if err.get("code").and_then(Value::as_i64) == Some(-32601) {
        ProviderError::Unsupported(detail)
    } else {
        ProviderError::Process(detail)
    };
    if err.get("code").and_then(Value::as_i64).is_some()
        && err.get("message").and_then(Value::as_str).is_some()
    {
        RpcFailure::Remote(failure)
    } else {
        RpcFailure::Local(failure)
    }
}

pub(super) fn dispatch_frame(
    msg: Value,
    pending: &PendingMap,
    redactor: Option<&SecretRedactor>,
    current_seq: u64,
    queue: &Mutex<InboundQueueState>,
) -> Option<RpcInbound> {
    if let Some(method) = msg.get("method").and_then(Value::as_str) {
        let id = msg.get("id").filter(|val| !val.is_null()).cloned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        return Some(match id {
            Some(req_id) => RpcInbound::Request {
                id: req_id,
                method: method.to_string(),
                params,
            },
            None => RpcInbound::Notification {
                method: method.to_string(),
                params,
            },
        });
    }

    let has_result_or_error =
        msg.get("result").is_some() || msg.get("error").is_some_and(|v| !v.is_null());
    // 非字符串/null 的 `method` 若同时无 `result`/`error`，视为畸形请求忽略而非响应。
    if msg.get("method").is_some() && !has_result_or_error {
        return None;
    }

    let id = msg.get("id").filter(|val| !val.is_null());
    let Some(resp_id) = id else {
        // 仅当 `id: null` 错误为协议级解析/请求错误（-32700/-32600）且仅有一个在途等待者时才归因失败，
        // 其余孤立错误帧仅记告警，避免无差别打断其它健康进行中的请求。
        if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
            let code = err.get("code").and_then(Value::as_i64);
            let is_parse_or_invalid = matches!(code, Some(-32700 | -32600));
            let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
            if is_parse_or_invalid && guard.len() == 1 {
                let map = std::mem::take(&mut *guard);
                drop(guard);
                for (_, (waiter, _)) in map {
                    let _ = waiter.send((Err(build_rpc_failure(err, redactor)), current_seq));
                }
            } else {
                drop(guard);
                tracing::warn!(
                    code = ?code,
                    "忽略孤立的 id:null JSON-RPC 错误帧，避免误杀无关在途请求"
                );
            }
        }
        return None;
    };
    let key = id_key(resp_id);
    let (waiter, track_turn_fence) = pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key)?;
    if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
        let _ = waiter.send((Err(build_rpc_failure(err, redactor)), current_seq));
    } else if let Some(result) = msg.get("result") {
        if track_turn_fence {
            queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .response_fence_seq = Some(current_seq);
        }
        let _ = waiter.send((Ok(result.clone()), current_seq));
    } else {
        let _ = waiter.send((
            Err(RpcFailure::Local(ProviderError::Process(
                "收到畸形 JSON-RPC 响应：缺少 result 和 error 字段".into(),
            ))),
            current_seq,
        ));
    }
    None
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(text) => format!("s:{text}"),
        Value::Number(num) => {
            if let Some(u) = num.as_u64() {
                format!("n:{u}")
            } else if let Some(i) = num.as_i64() {
                format!("n:{i}")
            } else if let Some(f) = num.as_f64()
                && f.is_finite()
                && f.fract() == 0.0
                && f >= 0.0
                && f < (1u64 << 53) as f64
            {
                format!("n:{}", f as u64)
            } else if let Some(f) = num.as_f64()
                && f.is_finite()
                && f.fract() == 0.0
                && f < 0.0
                && f > -((1u64 << 53) as f64)
            {
                format!("n:{}", f as i64)
            } else {
                format!("n:{num}")
            }
        }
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
