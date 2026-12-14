//! 双向 JSON-RPC 2.0 客户端（架在 `NdjsonChannel` 之上）。
//!
//! 同时支持：客户端请求/响应、服务端单向通知、以及服务端反向请求（如权限审批）回包，
//! 供 ACP（Cursor / Antigravity）与 Codex `app-server` 共同复用。

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::ProviderError;

const INBOUND_CHANNEL_CAP: usize = 512;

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

// 锁内只增删条目，不跨 await；调用方中止 future 也能同步清除等待项。
struct PendingCall<'a> {
    map: &'a PendingMap,
    key: String,
}
impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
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
        if let Some(rpc) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move { rpc.shutdown().await });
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
    inbound_tx: mpsc::Sender<RpcInbound>,
    closed: Arc<AtomicBool>,
}

impl JsonRpcClient {
    /// 包装一个已建立的 `NdjsonChannel`，启动后台分派循环。
    pub(crate) fn new(
        channel: NdjsonChannel,
        mut incoming: mpsc::Receiver<Value>,
    ) -> (Self, mpsc::Receiver<RpcInbound>) {
        let channel = Arc::new(channel);
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let (inbound_tx, inbound_rx) = mpsc::channel(INBOUND_CHANNEL_CAP);

        let pending_loop = Arc::clone(&pending);
        let closed_loop = Arc::clone(&closed);
        // 仅持有 stderr 句柄而非整条 `Arc<NdjsonChannel>`，避免超时取消丢弃客户端时永久泄漏子进程。
        let stderr_loop = channel.stderr_handle();
        let inbound_loop = inbound_tx.clone();

        tokio::spawn(async move {
            while let Some(msg) = incoming.recv().await {
                dispatch_frame(msg, &pending_loop, &inbound_loop).await;
            }
            closed_loop.store(true, Ordering::SeqCst);
            let stderr = {
                let guard = stderr_loop.lock().await;
                String::from_utf8_lossy(&guard).trim().to_string()
            };
            let reason = if stderr.is_empty() {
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
            let _ = inbound_loop.send(RpcInbound::Closed { stderr }).await;
        });

        let client = Self {
            channel,
            next_id: AtomicU64::new(1),
            pending,
            inbound_tx,
            closed,
        };
        (client, inbound_rx)
    }

    /// 拉起子进程并完成 `initialize` 握手：spawn -> 启动入站泵 -> 带超时握手，失败即回收子进程。
    pub(crate) async fn launch_with_init(
        bin: &Path,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
        init_params: Value,
        timeout: Duration,
        spawn_pump: impl FnOnce(Arc<Self>, mpsc::Receiver<RpcInbound>),
    ) -> Result<(Arc<Self>, Value, ShutdownGuard), ProviderError> {
        let (channel, raw_rx) = NdjsonChannel::spawn(bin, args, cwd, env)?;
        let (rpc, inbound_rx) = Self::new(channel, raw_rx);
        let rpc = Arc::new(rpc);
        let guard = ShutdownGuard(Some(Arc::clone(&rpc)));
        spawn_pump(Arc::clone(&rpc), inbound_rx);
        match rpc.call("initialize", init_params, Some(timeout)).await {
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
        let (rpc, inbound) = Self::new(channel, raw_rx);
        drop(inbound);
        let out = tokio::time::timeout(timeout, f(&rpc)).await.ok().flatten();
        rpc.shutdown().await;
        out
    }

    /// 投递并等待入站同步栅栏，保证此前全部 `Notification` 已由 `pump_inbound` 消费完毕。
    pub(crate) async fn flush_inbound(&self) -> Result<(), ProviderError> {
        let (tx, rx) = oneshot::channel();
        let drained = tokio::time::timeout(Duration::from_secs(2), async {
            self.inbound_tx.send(RpcInbound::Barrier(tx)).await.ok()?;
            rx.await.ok()
        })
        .await;
        if matches!(drained, Ok(Some(()))) {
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

    pub(crate) async fn call_detailed(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, RpcFailure> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let pending = PendingCall {
            map: &self.pending,
            key: id.to_string(),
        };
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_closed() {
                return Err(RpcFailure::Local(ProviderError::Process(
                    "JSON-RPC 通道已关闭".into(),
                )));
            }
            guard.insert(pending.key.clone(), tx);
        }
        let frame = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        self.channel.send(&frame).await.map_err(RpcFailure::Local)?;
        let received = match timeout {
            Some(limit) => tokio::time::timeout(limit, rx).await.map_err(|_| {
                RpcFailure::Local(ProviderError::Process(format!(
                    "JSON-RPC 调用 `{method}` 超时"
                )))
            })?,
            None => rx.await,
        };
        received.map_err(|_| {
            RpcFailure::Local(ProviderError::Process("JSON-RPC 等待响应时通道断开".into()))
        })?
    }

    /// 发送单向 JSON-RPC 通知（无 `id`）。
    pub(crate) async fn notify(&self, method: &str, params: Value) -> Result<(), ProviderError> {
        let frame = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.channel.send(&frame).await
    }

    /// 回复服务端发起的反向请求（成功结果）。
    pub(crate) async fn reply_ok(&self, id: Value, result: Value) -> Result<(), ProviderError> {
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        });
        self.channel.send(&frame).await
    }

    /// 回复服务端发起的反向请求（错误结果）。
    pub(crate) async fn reply_error(
        &self,
        id: Value,
        code: i64,
        message: &str,
    ) -> Result<(), ProviderError> {
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        });
        self.channel.send(&frame).await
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

    pub(crate) async fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.channel.shutdown().await;
    }
}

async fn dispatch_frame(msg: Value, pending: &PendingMap, inbound_tx: &mpsc::Sender<RpcInbound>) {
    let has_method = msg.get("method").and_then(Value::as_str).is_some();
    let id = msg.get("id").filter(|val| !val.is_null()).cloned();

    if has_method {
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let event = match id {
            Some(req_id) => RpcInbound::Request {
                id: req_id,
                method,
                params,
            },
            None => RpcInbound::Notification { method, params },
        };
        let _ = inbound_tx.send(event).await;
        return;
    }

    let Some(resp_id) = id else {
        return;
    };
    let key = id_key(&resp_id);
    let waiter = pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key);
    let Some(waiter) = waiter else {
        return;
    };
    if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
        let detail = format_rpc_error(err);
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
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(text) => text.clone(),
        Value::Number(num) => num.to_string(),
        other => other.to_string(),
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
mod tests {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use super::*;

    #[tokio::test]
    async fn lost_inbound_consumer_fails_closed() {
        let (io, _peer) = tokio::io::duplex(512);
        let (reader, writer) = tokio::io::split(io);
        let (ch, rx) = NdjsonChannel::from_streams(writer, reader);
        let (rpc, inbound) = JsonRpcClient::new(ch, rx);
        drop(inbound);
        assert!(rpc.flush_inbound().await.is_err());
        assert!(rpc.is_closed());
    }

    #[tokio::test]
    async fn handles_call_notification_and_reverse_request() {
        let (client_io, server_io) = tokio::io::duplex(8192);
        let (client_r, client_w) = tokio::io::split(client_io);
        let (server_r, mut server_w) = tokio::io::split(server_io);

        let (ch, rx) = NdjsonChannel::from_streams(client_w, client_r);
        let (rpc, mut inbound) = JsonRpcClient::new(ch, rx);
        let rpc = Arc::new(rpc);

        let rpc_call = Arc::clone(&rpc);
        let call_task = tokio::spawn(async move {
            rpc_call
                .call("ping", json!({"n": 1}), Some(Duration::from_secs(2)))
                .await
        });

        let mut server_lines = BufReader::new(server_r).lines();
        let req_line = server_lines
            .next_line()
            .await
            .expect("read req")
            .expect("req exists");
        let req: Value = serde_json::from_str(&req_line).expect("json req");
        assert_eq!(req["method"], "ping");

        // 服务端先推送一条通知与一条反向审批请求，再返回原调用结果。
        let frames = [
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {"ok": 1}}),
            json!({"jsonrpc": "2.0", "id": 99, "method": "session/request_permission", "params": {"x": 2}}),
            json!({"jsonrpc": "2.0", "id": req["id"], "result": {"pong": true}}),
        ];
        for frame in frames {
            let text = format!("{}\n", serde_json::to_string(&frame).expect("ser"));
            server_w.write_all(text.as_bytes()).await.expect("write");
        }
        server_w.flush().await.expect("flush");

        assert!(matches!(
            inbound.recv().await,
            Some(RpcInbound::Notification { method, .. }) if method == "session/update"
        ));
        let rev_id = match inbound.recv().await {
            Some(RpcInbound::Request { id, method, .. })
                if method == "session/request_permission" =>
            {
                id
            }
            other => panic!("unexpected inbound: {other:?}"),
        };
        rpc.reply_ok(rev_id, json!({"outcome": "selected"}))
            .await
            .expect("reply ok");

        let reply_line = server_lines
            .next_line()
            .await
            .expect("read reply")
            .expect("reply exists");
        let reply: Value = serde_json::from_str(&reply_line).expect("json reply");
        assert_eq!(reply["id"], 99);
        assert_eq!(reply["result"]["outcome"], "selected");

        let res = call_task.await.expect("join").expect("rpc result");
        assert_eq!(res["pong"], true);
        rpc.shutdown().await;
    }

    #[tokio::test]
    async fn dropped_call_and_local_timeout_do_not_leave_pending_entries() {
        let (io, _peer) = tokio::io::duplex(1024);
        let (r, w) = tokio::io::split(io);
        let (ch, rx) = NdjsonChannel::from_streams(w, r);
        let (rpc, _inbound) = JsonRpcClient::new(ch, rx);
        {
            let mut call = Box::pin(rpc.call("turn/steer", Value::Null, None));
            tokio::select! { biased;
                _ = &mut call => panic!("不应收到回包"),
                _ = std::future::ready(()) => {}
            }
            assert_eq!(rpc.pending.lock().unwrap().len(), 1);
        }
        assert!(rpc.pending.lock().unwrap().is_empty());
        let result = rpc
            .call_detailed("session/load", Value::Null, Some(Duration::ZERO))
            .await;
        assert!(matches!(result, Err(RpcFailure::Local(_))));
        assert!(rpc.pending.lock().unwrap().is_empty());
        assert!(!rpc.is_closed());
    }

    #[tokio::test]
    async fn cancelled_handshake_closes_rpc_even_while_pump_owns_it() {
        let (io, _peer) = tokio::io::duplex(1024);
        let (r, w) = tokio::io::split(io);
        let (ch, rx) = NdjsonChannel::from_streams(w, r);
        let (rpc, mut inbound) = JsonRpcClient::new(ch, rx);
        let rpc = Arc::new(rpc);
        drop(ShutdownGuard(Some(Arc::clone(&rpc))));
        let event = tokio::time::timeout(Duration::from_secs(1), inbound.recv())
            .await
            .unwrap();
        assert!(matches!(event, Some(RpcInbound::Closed { .. })));
        assert!(rpc.is_closed());
    }

    #[tokio::test]
    async fn only_valid_error_responses_are_remote_rejections() {
        let (io, peer) = tokio::io::duplex(1024);
        let (r, w) = tokio::io::split(io);
        let (ch, rx) = NdjsonChannel::from_streams(w, r);
        let (rpc, _inbound) = JsonRpcClient::new(ch, rx);
        let mut peer = BufReader::new(peer);
        for (error, remote) in [
            (json!({"code":-32000, "message":"session not found"}), true),
            (json!({"message":"缺少错误码"}), false),
        ] {
            let server = async {
                let mut line = String::new();
                peer.read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let res = json!({"id":req["id"], "error":error});
                peer.get_mut()
                    .write_all(format!("{res}\n").as_bytes())
                    .await
                    .unwrap();
            };
            let call =
                rpc.call_detailed("thread/resume", Value::Null, Some(Duration::from_secs(1)));
            let (result, ()) =
                tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(call, server) })
                    .await
                    .unwrap();
            assert_eq!(matches!(result.unwrap_err(), RpcFailure::Remote(_)), remote);
        }
    }
}
