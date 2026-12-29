//! 双向 JSON-RPC 2.0 客户端（架在 `NdjsonChannel` 之上）。
//!
//! 同时支持：客户端请求/响应、服务端单向通知、以及服务端反向请求（如权限审批）回包，
//! 供 ACP（Antigravity 等标准 ACP CLI）与 Codex `app-server` 共同复用。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};

use super::jsonrpc_guard::{
    InboundQueueState, MAX_BUFFERED_INBOUND, MAX_BUFFERED_INBOUND_BYTES, PendingMap,
    apply_redactor, dispatch_frame, estimate_inbound_bytes, spawn_inbound_forwarder,
    trigger_channel_shutdown,
};
pub(crate) use super::jsonrpc_guard::{JsonRpcLaunch, RpcFailure, RpcInbound, RpcResponseWaiter};
use super::ndjson_io::{BoundedRx, bounded_channel};
use crate::redact::SecretRedactor;
use crate::stdio::ndjson::{NdjsonChannel, read_stderr_snapshot};
use crate::traits::ProviderError;

const INBOUND_CHANNEL_CAP: usize = 512;
const BARRIER_TIMEOUT: Duration = Duration::from_secs(2);

/// 双向 JSON-RPC 2.0 客户端句柄。
pub(crate) struct JsonRpcClient {
    channel: Arc<NdjsonChannel>,
    next_id: AtomicU64,
    pending: PendingMap,
    inbound_state: Arc<Mutex<InboundQueueState>>,
    inbound_notify: Arc<tokio::sync::Notify>,
    inbound_drained: Arc<watch::Sender<bool>>,
    closed: Arc<AtomicBool>,
    closed_tx: watch::Sender<bool>,
}

impl JsonRpcClient {
    /// 包装一个已建立的 `NdjsonChannel`，启动后台分派循环。
    pub(crate) fn new(
        channel: NdjsonChannel,
        incoming: BoundedRx<Value>,
    ) -> (Self, BoundedRx<RpcInbound>) {
        Self::with_redactor(channel, incoming, None)
    }

    /// 包装 `NdjsonChannel` 并注入脱敏规则，确保错误与 stderr 在离开传输层前即完成脱敏。
    pub(crate) fn with_redactor(
        channel: NdjsonChannel,
        incoming: BoundedRx<Value>,
        redactor: Option<SecretRedactor>,
    ) -> (Self, BoundedRx<RpcInbound>) {
        Self::with_redactor_and_budget(channel, incoming, redactor, MAX_BUFFERED_INBOUND_BYTES)
    }

    pub(super) fn with_redactor_and_budget(
        channel: NdjsonChannel,
        mut incoming: BoundedRx<Value>,
        redactor: Option<SecretRedactor>,
        max_buffered_bytes: usize,
    ) -> (Self, BoundedRx<RpcInbound>) {
        use std::collections::HashMap;
        let channel = Arc::new(channel);
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let (closed_tx, _) = watch::channel(false);
        let (inbound_tx, inbound_rx) = bounded_channel(INBOUND_CHANNEL_CAP, max_buffered_bytes);

        let pending_loop = Arc::clone(&pending);
        let closed_loop = Arc::clone(&closed);
        let closed_tx_loop = closed_tx.clone();
        // 仅持有弱引用与 stderr 句柄，避免超时取消丢弃客户端时循环强引用泄漏子进程。
        let stderr_loop = channel.stderr_handle();
        let mut stderr_done_loop = channel.stderr_done();
        let ch_weak_dispatch = Arc::downgrade(&channel);

        // 响应帧直接唤醒 pending（绝不经过 inbound_tx 背压），通知/反向请求经有界内存队列解耦转发，杜绝队头阻塞死锁。
        let inbound_state = Arc::new(Mutex::new(InboundQueueState::default()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let (inbound_drained_tx, _) = watch::channel(false);
        let inbound_drained = Arc::new(inbound_drained_tx);

        spawn_inbound_forwarder(
            Arc::clone(&inbound_state),
            Arc::clone(&notify),
            inbound_tx,
            Arc::downgrade(&channel),
        );

        let queue_dispatch = Arc::clone(&inbound_state);
        let notify_dispatch = Arc::clone(&notify);
        tokio::spawn(async move {
            let mut overflowed = false;
            let mut consumer_dead = false;
            while let Some(msg) = incoming.recv().await {
                let current_seq = {
                    let q = queue_dispatch.lock().unwrap_or_else(|e| e.into_inner());
                    if q.dead {
                        consumer_dead = true;
                        break;
                    }
                    q.next_seq
                };
                if let Some(event) = dispatch_frame(
                    msg,
                    &pending_loop,
                    redactor.as_ref(),
                    current_seq,
                    &queue_dispatch,
                ) {
                    let bytes = estimate_inbound_bytes(&event);
                    let mut q = queue_dispatch.lock().unwrap_or_else(|e| e.into_inner());
                    if q.dead {
                        consumer_dead = true;
                        break;
                    }
                    if q.items.len() >= MAX_BUFFERED_INBOUND
                        || (!q.items.is_empty()
                            && q.buffered_bytes.saturating_add(bytes) > max_buffered_bytes)
                    {
                        overflowed = true;
                        break;
                    }
                    q.next_seq = q.next_seq.saturating_add(1);
                    let seq = q.next_seq;
                    q.buffered_bytes = q.buffered_bytes.saturating_add(bytes);
                    q.items.push_back((seq, event, bytes));
                    drop(q);
                    notify_dispatch.notify_one();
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
            for (_, (waiter, _)) in map {
                let _ = waiter.send((
                    Err(RpcFailure::Local(ProviderError::Process(reason.clone()))),
                    0,
                ));
            }
            let close_stderr = if overflowed || consumer_dead {
                crate::session_kit::append_stderr_detail(&reason, &stderr)
            } else {
                stderr
            };
            {
                let mut q = queue_dispatch.lock().unwrap_or_else(|e| e.into_inner());
                if overflowed {
                    q.overflowed = true;
                    // 积压溢出后直接清空失控队列，确保 `Closed` 立刻送达消费端。
                    q.items.clear();
                    q.buffered_bytes = 0;
                }
                q.response_fence_seq = None;
                if !q.dead {
                    q.next_seq = q.next_seq.saturating_add(1);
                    let seq = q.next_seq;
                    q.items.push_back((
                        seq,
                        RpcInbound::Closed {
                            stderr: close_stderr,
                        },
                        0,
                    ));
                }
                q.done = true;
            }
            notify_dispatch.notify_one();
            let _ = closed_tx_loop.send(true);
        });

        let client = Self {
            channel,
            next_id: AtomicU64::new(1),
            pending,
            inbound_state,
            inbound_notify: notify,
            inbound_drained,
            closed,
            closed_tx,
        };
        (client, inbound_rx)
    }

    /// 由消费端入站泵退出前调用，通知回合收尾逻辑已消费完尾部通知。
    pub(crate) fn mark_inbound_drained(&self) {
        let _ = self.inbound_drained.send(true);
    }

    /// 解除 `session/prompt` 响应后暂缓转发迟到通知的栅栏（用于取消收尾等不调用 `drain_inbound_on_turn_end` 的路径）。
    pub(crate) fn clear_turn_fence(&self) {
        let mut q = self.inbound_state.lock().unwrap_or_else(|e| e.into_inner());
        q.response_fence_seq = None;
        q.last_turn_response_seq = None;
        drop(q);
        self.inbound_notify.notify_one();
    }

    /// 回合收尾专用排空：即使管道紧随回包 EOF，仍等在途尾部通知处理完毕再结束回合；
    /// 遇队列积压溢出或消费端失联立即失败关闭，绝不放任积压无限增长。
    pub(crate) async fn drain_inbound_on_turn_end(&self) -> Result<(), ProviderError> {
        enum DrainAction {
            Barrier(oneshot::Receiver<()>),
            WaitDrained,
            Overflowed,
            FailClosed,
        }
        let action = {
            let mut q = self.inbound_state.lock().unwrap_or_else(|e| e.into_inner());
            let resp_seq = q
                .last_turn_response_seq
                .take()
                .or_else(|| q.response_fence_seq.take());
            q.response_fence_seq = None;
            if q.overflowed {
                DrainAction::Overflowed
            } else if q.consumer_dropped && !*self.inbound_drained.borrow() {
                DrainAction::FailClosed
            } else if q.dead {
                DrainAction::WaitDrained
            } else if let Some(anchor) = resp_seq
                && let Some(insert_idx) = q.items.iter().position(|(seq, ev, _)| {
                    *seq > anchor || matches!(ev, RpcInbound::Closed { .. })
                })
            {
                // 将栅栏锚定在响应到达时刻，避免迟到的尾部通知抢先混入已完成回合。
                let (tx, rx) = oneshot::channel();
                q.items
                    .insert(insert_idx, (anchor, RpcInbound::Barrier(tx), 0));
                DrainAction::Barrier(rx)
            } else if let Some(closed_idx) = q
                .items
                .iter()
                .rposition(|(_, ev, _)| matches!(ev, RpcInbound::Closed { .. }))
            {
                let (tx, rx) = oneshot::channel();
                let seq = q.next_seq;
                q.items
                    .insert(closed_idx, (seq, RpcInbound::Barrier(tx), 0));
                DrainAction::Barrier(rx)
            } else if !q.done {
                if q.items.len() >= MAX_BUFFERED_INBOUND {
                    DrainAction::FailClosed
                } else {
                    let (tx, rx) = oneshot::channel();
                    let seq = q.next_seq;
                    q.items.push_back((seq, RpcInbound::Barrier(tx), 0));
                    DrainAction::Barrier(rx)
                }
            } else {
                DrainAction::WaitDrained
            }
        };
        match action {
            DrainAction::Barrier(rx) => self.await_barrier(rx).await,
            DrainAction::Overflowed => {
                self.shutdown().await;
                Err(ProviderError::Process(
                    "底层常驻进程入站消息积压超限，已断开".into(),
                ))
            }
            DrainAction::FailClosed => {
                self.shutdown().await;
                Err(ProviderError::Process(
                    "无法确认入站消息已处理完毕，已关闭连接".into(),
                ))
            }
            DrainAction::WaitDrained => {
                let mut drained_rx = self.inbound_drained.subscribe();
                if *drained_rx.borrow()
                    || matches!(
                        tokio::time::timeout(BARRIER_TIMEOUT, drained_rx.wait_for(|d| *d)).await,
                        Ok(Ok(_))
                    )
                {
                    Ok(())
                } else {
                    self.shutdown().await;
                    Err(ProviderError::Process(
                        "无法确认入站消息已处理完毕，已关闭连接".into(),
                    ))
                }
            }
        }
    }

    /// 投递并等待入站同步栅栏，保证此前全部 `Notification` / `Request` 已由 `pump_inbound` 消费完毕。
    pub(crate) async fn flush_inbound(&self) -> Result<(), ProviderError> {
        let wait_rx = {
            let mut q = self.inbound_state.lock().unwrap_or_else(|e| e.into_inner());
            if q.dead || q.done || q.overflowed || q.items.len() >= MAX_BUFFERED_INBOUND {
                None
            } else {
                let (tx, rx) = oneshot::channel();
                let seq = q.next_seq;
                q.items.push_back((seq, RpcInbound::Barrier(tx), 0));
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
        if matches!(tokio::time::timeout(BARRIER_TIMEOUT, rx).await, Ok(Ok(()))) {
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
        self.start_call_inner(method, params, method == "session/prompt")
            .await
    }

    async fn start_call_inner(
        &self,
        method: &str,
        params: Value,
        track_turn_barrier: bool,
    ) -> Result<RpcResponseWaiter, ProviderError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let key = format!("n:{id}");
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_closed() {
                return Err(ProviderError::Process("JSON-RPC 通道已关闭".into()));
            }
            guard.insert(key.clone(), (tx, track_turn_barrier));
        }
        let waiter = RpcResponseWaiter {
            pending: Arc::clone(&self.pending),
            key,
            rx,
            inbound_state: track_turn_barrier.then(|| Arc::clone(&self.inbound_state)),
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
            .start_call_inner(method, params, false)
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

    pub(crate) fn is_writable(&self) -> bool {
        !self.closed.load(Ordering::SeqCst) && self.channel.is_writable()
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

    pub(crate) fn abort_and_kill_sync(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self.closed_tx.send(true);
        self.channel.abort_and_kill_sync();
    }

    pub(crate) async fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self.closed_tx.send(true);
        self.channel.shutdown().await;
    }

    #[cfg(test)]
    pub(crate) async fn wait_closed(&self) {
        let mut rx = self.closed_tx.subscribe();
        let _ = rx.wait_for(|&closed| closed).await;
    }
}

#[cfg(test)]
#[path = "jsonrpc_tests.rs"]
mod tests;
