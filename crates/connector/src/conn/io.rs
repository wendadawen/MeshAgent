//! 单条连接的异步读写任务管理：最新覆盖心跳槽、写进展追踪、RPC 超时前跳过写入与异常断连即时止损。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use mesh_protocol::{ClientFrame, Event, RpcResult, ServerFrame};
use mesh_transport::Channel;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::frames::FrameSlots;
use crate::traits::ConnectorError;

use super::SessionEnd;

/// 单连接最大同时在途 RPC 数量上限，防超时后堆积泄漏。
pub(super) const MAX_PENDING_RPCS: usize = 256;

pub(super) struct PendingWaiter {
    pub(super) reply_tx: oneshot::Sender<Result<mesh_protocol::Reply, ConnectorError>>,
    pub(super) submitted_at: Instant,
}

pub(super) type Pending = HashMap<u64, PendingWaiter>;

pub(super) enum Incoming {
    Wire(Box<ServerFrame>),
    Preview(u64),
}

pub(super) struct IncomingItem {
    pub(super) received_at: Instant,
    pub(super) kind: Incoming,
}

pub(super) struct OutboundHeartbeat {
    pub(super) seq: u64,
    pub(super) payload: Vec<u8>,
}

/// 单槽最新覆盖式心跳通道：慢上传期间叠加唤醒只保留最新心跳，永不因容量满误断健康链路。
#[derive(Default)]
pub(super) struct HeartbeatSlot {
    pending: StdMutex<Option<OutboundHeartbeat>>,
    closed: AtomicBool,
    notify: Notify,
}

impl HeartbeatSlot {
    pub(super) fn push(&self, item: OutboundHeartbeat) -> Result<(), SessionEnd> {
        if self.closed.load(Ordering::Acquire) {
            return Err(SessionEnd::Lost("发送通道已关闭".into()));
        }
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = Some(item);
        self.notify.notify_one();
        Ok(())
    }

    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    async fn recv(&self) -> Option<OutboundHeartbeat> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(item) = self
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
            {
                return Some(item);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            notified.await;
        }
    }
}

pub(super) struct OutboundRpc {
    pub(super) payload: Vec<u8>,
    pub(super) deadline: Instant,
}

pub(super) struct ConnTasks {
    pub(super) reader: JoinHandle<()>,
    pub(super) writer: JoinHandle<()>,
}

impl Drop for ConnTasks {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

fn elapsed_us(base: Instant) -> u64 {
    u64::try_from(base.elapsed().as_micros())
        .unwrap_or(u64::MAX)
        .max(1)
}

pub(super) struct ConnIo {
    pub(super) incoming: mpsc::Receiver<Result<IncomingItem, SessionEnd>>,
    pub(super) heartbeat: Arc<HeartbeatSlot>,
    pub(super) outgoing: mpsc::Sender<OutboundRpc>,
    pub(super) base: Instant,
    pub(super) channel: Option<Arc<dyn Channel>>,
    pub(super) sent_hb_seq: Arc<AtomicU64>,
    pub(super) sent_hb_at_us: Arc<AtomicU64>,
    pub(super) writing_hb_seq: Arc<AtomicU64>,
    pub(super) write_started_us: Arc<AtomicU64>,
    pub(super) last_write_progress_us: Arc<AtomicU64>,
    pub(super) frame_gen: Arc<AtomicU64>,
    pub(super) tasks: Option<ConnTasks>,
}

impl ConnIo {
    pub(super) fn start(channel: Box<dyn Channel>, frames: Arc<FrameSlots>, hub: String) -> Self {
        let base = Instant::now();
        let channel: Arc<dyn Channel> = Arc::from(channel);
        let reader_ch = Arc::clone(&channel);
        let writer_ch = Arc::clone(&channel);
        let (in_tx, incoming) = mpsc::channel(64);
        let heartbeat = Arc::new(HeartbeatSlot::default());
        let hb_writer = Arc::clone(&heartbeat);
        let (outgoing, mut out_rx) = mpsc::channel::<OutboundRpc>(MAX_PENDING_RPCS);
        let sent_hb_seq = Arc::new(AtomicU64::new(0));
        let sent_hb_at_us = Arc::new(AtomicU64::new(0));
        let writing_hb_seq = Arc::new(AtomicU64::new(0));
        let write_started_us = Arc::new(AtomicU64::new(0));
        let last_write_progress_us = Arc::new(AtomicU64::new(0));
        let sent_hb_writer = Arc::clone(&sent_hb_seq);
        let sent_hb_at_writer = Arc::clone(&sent_hb_at_us);
        let writing_hb_writer = Arc::clone(&writing_hb_seq);
        let write_started_writer = Arc::clone(&write_started_us);
        let progress_writer = Arc::clone(&last_write_progress_us);
        // 新建连接在握手晋升前默认不具备写 FrameSlots 权限，杜绝未晋升或排空期旧连接污染画面槽。
        let frame_gen = Arc::new(AtomicU64::new(0));
        let frame_gen_reader = Arc::clone(&frame_gen);

        // 写任务遇发送失败时立即通知读任务注入 SessionEnd::Lost，避免半开连接在握手/稳态假活等待超时。
        let (write_fail_tx, mut write_fail_rx) = oneshot::channel::<SessionEnd>();

        let reader = tokio::spawn(async move {
            let mut write_failed = false;
            loop {
                let recv_res = tokio::select! {
                    biased;
                    res = &mut write_fail_rx, if !write_failed => match res {
                        Ok(end) => {
                            let _ = in_tx.send(Err(end)).await;
                            break;
                        }
                        Err(_) => {
                            write_failed = true;
                            continue;
                        }
                    },
                    res = reader_ch.recv() => res,
                };
                let item = match recv_res {
                    Ok(Some(bytes)) => {
                        let received_at = Instant::now();
                        let conn_gen = frame_gen_reader.load(Ordering::Acquire);
                        decode_server(&bytes).map(|frame| {
                            let kind = match frame {
                                ServerFrame::Event { envelope }
                                    if matches!(
                                        envelope.event,
                                        Event::WebScreencastFrame { .. }
                                    ) =>
                                {
                                    frames
                                        .offer_for_conn(&hub, conn_gen, envelope)
                                        .map(Incoming::Preview)
                                }
                                frame => {
                                    if let ServerFrame::Event { envelope } = &frame {
                                        match &envelope.event {
                                            Event::WebPreviewFailed { tab_id, .. } => {
                                                frames.detach_for_conn(&hub, conn_gen, tab_id)
                                            }
                                            Event::WebTargetsChanged { owner_id, .. } => {
                                                frames.invalidate_for_conn(&hub, conn_gen, owner_id)
                                            }
                                            _ => {}
                                        }
                                    }
                                    Some(Incoming::Wire(Box::new(frame)))
                                }
                            };
                            kind.map(|kind| IncomingItem { received_at, kind })
                        })
                    }
                    Ok(None) => Err(SessionEnd::Lost("连接已关闭".into())),
                    Err(err) => Err(SessionEnd::Lost(err.to_string())),
                };
                let Some(item) = item.transpose() else {
                    continue;
                };
                let stop = item.is_err();
                if in_tx.send(item).await.is_err() || stop {
                    break;
                }
            }
        });

        let writer = tokio::spawn(async move {
            let mut hb_closed = false;
            let mut out_closed = false;
            while !(hb_closed && out_closed) {
                let next = tokio::select! {
                    biased;
                    hb = hb_writer.recv(), if !hb_closed => match hb {
                        Some(item) => Some((item.payload, Some(item.seq))),
                        None => {
                            hb_closed = true;
                            None
                        }
                    },
                    rpc = out_rx.recv(), if !out_closed => match rpc {
                        Some(item) => {
                            // 调用方已超时放弃的 RPC 严禁在慢写解除后幽灵写出。
                            if Instant::now() >= item.deadline {
                                None
                            } else {
                                Some((item.payload, None))
                            }
                        }
                        None => {
                            out_closed = true;
                            None
                        }
                    },
                };
                let Some((payload, hb_seq)) = next else {
                    continue;
                };
                if let Some(seq) = hb_seq {
                    writing_hb_writer.store(seq, Ordering::Release);
                }
                write_started_writer.store(elapsed_us(base), Ordering::Release);
                let send_res = writer_ch.send(payload).await;
                if let Err(err) = send_res {
                    let _ = write_fail_tx.send(SessionEnd::Lost(format!("发送失败: {err}")));
                    out_rx.close();
                    break;
                }
                let now_us = elapsed_us(base);
                progress_writer.store(now_us, Ordering::Release);
                if let Some(seq) = hb_seq {
                    // 先落时间戳再发布 seq，最后再清零 writing 标志，消除读端瞬时误判心跳超时的窗口。
                    sent_hb_at_writer.store(now_us, Ordering::Release);
                    sent_hb_writer.store(seq, Ordering::Release);
                }
                write_started_writer.store(0, Ordering::Release);
                if hb_seq.is_some() {
                    writing_hb_writer.store(0, Ordering::Release);
                }
            }
            write_started_writer.store(0, Ordering::Release);
            writing_hb_writer.store(0, Ordering::Release);
            hb_writer.close();
            out_rx.close();
            let _ = writer_ch.close().await;
        });

        Self {
            incoming,
            heartbeat,
            outgoing,
            base,
            channel: Some(channel),
            sent_hb_seq,
            sent_hb_at_us,
            writing_hb_seq,
            write_started_us,
            last_write_progress_us,
            frame_gen,
            tasks: Some(ConnTasks { reader, writer }),
        }
    }

    pub(super) fn activate_frames(&self, conn_gen: u64) {
        self.frame_gen.store(conn_gen, Ordering::Release);
    }

    pub(super) fn deactivate_frames(&self) {
        self.frame_gen.store(0, Ordering::Release);
    }

    /// 若写任务正在执行底层 `send()`，返回该次写入的起始单调时间戳。
    pub(super) fn write_started_at(&self) -> Option<Instant> {
        let us = self.write_started_us.load(Ordering::Acquire);
        (us > 0).then(|| self.base + Duration::from_micros(us))
    }

    /// 当前写任务是否正在发送心跳（含更早发出但仍卡在底层发送中的心跳，防止休眠重发新 `hb_seq` 绕过判定导致超时翻倍）。
    pub(super) fn is_writing_hb(&self, seq: u64) -> bool {
        let writing = self.writing_hb_seq.load(Ordering::Acquire);
        seq > 0 && writing > 0 && writing <= seq
    }

    /// 若 `seq` 号心跳已实际写上底层连接，返回其精确单调上线时刻。
    pub(super) fn hb_sent_at(&self, seq: u64) -> Option<Instant> {
        if self.sent_hb_seq.load(Ordering::Acquire) < seq {
            return None;
        }
        let us = self.sent_hb_at_us.load(Ordering::Acquire);
        (us > 0).then(|| self.base + Duration::from_micros(us))
    }

    /// 返回最近一次底层分片或完整帧写推进的单调时间戳。
    pub(super) fn last_write_progress(&self) -> Option<Instant> {
        let frame_progress = {
            let us = self.last_write_progress_us.load(Ordering::Acquire);
            (us > 0).then(|| self.base + Duration::from_micros(us))
        };
        let chunk_progress = self.channel.as_ref().and_then(|c| c.last_write_progress());
        match (frame_progress, chunk_progress) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    #[cfg(test)]
    pub(super) fn note_write_progress_for_test(&self) {
        self.last_write_progress_us
            .store(elapsed_us(self.base), Ordering::Release);
    }

    /// 立即中止读写任务而不等待网络层 `close()` 超时（用于半开旧连接被替代连接接管）。
    pub(super) fn abort_tasks(&mut self) {
        self.heartbeat.close();
        if let Some(tasks) = self.tasks.take() {
            drop(tasks);
        }
    }

    pub(super) async fn shutdown(mut self, end: &SessionEnd, pending: Pending, hub_id: &str) {
        if let Some(mut tasks) = self.tasks.take() {
            // 仅主动关闭且无在途请求时允许有界排空并优雅发送 Close 帧；
            // 异常退出或仍有在途待结算请求时先中止写任务并等待析构，杜绝主动断开幽灵发包。
            if !matches!(end, SessionEnd::Cancelled) || !pending.is_empty() {
                tasks.writer.abort();
            }
            self.heartbeat.close();
            drop(self.outgoing);
            if tokio::time::timeout(Duration::from_secs(1), &mut tasks.writer)
                .await
                .is_err()
            {
                tasks.writer.abort();
                let _ = (&mut tasks.writer).await;
            }
            tasks.reader.abort();
            let _ = (&mut tasks.reader).await;
        }
        fail_pending(pending, hub_id, end);
    }
}

pub(super) enum SendRpcError {
    /// 发送队列瞬时写满：仅回滚本次 RPC 并返回超时，绝不销毁整条健康连接。
    Full,
    /// 序列化或通道已关闭等不可恢复错误。
    Fatal(SessionEnd),
}

pub(super) fn encode_client_frame(frame: &ClientFrame) -> Result<Vec<u8>, SessionEnd> {
    serde_json::to_vec(frame).map_err(|err| SessionEnd::Lost(format!("编码失败: {err}")))
}

pub(super) fn try_reserve_rpc(
    tx: &mpsc::Sender<OutboundRpc>,
) -> Result<mpsc::Permit<'_, OutboundRpc>, SendRpcError> {
    tx.try_reserve().map_err(|err| match err {
        mpsc::error::TrySendError::Full(()) => SendRpcError::Full,
        mpsc::error::TrySendError::Closed(()) => {
            SendRpcError::Fatal(SessionEnd::Lost("发送通道已关闭".into()))
        }
    })
}

pub(super) fn send_rpc(
    tx: &mpsc::Sender<OutboundRpc>,
    frame: &ClientFrame,
    deadline: Instant,
) -> Result<(), SendRpcError> {
    let permit = try_reserve_rpc(tx)?;
    let payload = encode_client_frame(frame).map_err(SendRpcError::Fatal)?;
    permit.send(OutboundRpc { payload, deadline });
    Ok(())
}

/// 附着指令在发送时即预建帧槽。调用方超时退出后，RPC 和它的预留槽必须一起回收。
pub(super) fn reap_abandoned(pending: &mut Pending, frames: &FrameSlots, hub: &str) {
    pending.retain(|&id, waiter| {
        if waiter.reply_tx.is_closed() {
            frames.reject(hub, id);
            return false;
        }
        true
    });
}

pub(super) fn settle_rpc_response(
    pending: &mut Pending,
    frames: &FrameSlots,
    hub_id: &str,
    id: u64,
    result: RpcResult,
) {
    if let Some(waiter) = pending.remove(&id) {
        let mapped = match result {
            RpcResult::Ok(reply) => Ok(*reply),
            RpcResult::Err(err) => Err(ConnectorError::Remote(err)),
        };
        let failed = mapped.is_err();
        if waiter.reply_tx.send(mapped).is_err() || failed {
            frames.reject(hub_id, id);
        }
    }
}

pub(super) fn fail_pending(pending: Pending, hub_id: &str, end: &SessionEnd) {
    for (_, waiter) in pending {
        let err = match end {
            SessionEnd::Rejected(error) => ConnectorError::Remote(error.clone()),
            _ => ConnectorError::Disconnected(hub_id.to_owned()),
        };
        let _ = waiter.reply_tx.send(Err(err));
    }
}

fn decode_server(bytes: &[u8]) -> Result<ServerFrame, SessionEnd> {
    serde_json::from_slice(bytes).map_err(|err| SessionEnd::Lost(format!("解码失败: {err}")))
}
